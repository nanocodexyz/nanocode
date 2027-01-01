use std::borrow::Cow;

use nanocode_gatelog::{Block, Status};
use nanocode_tool_contracts::ToolOutput;
use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};

pub struct Extracted {
    pub blocks: Vec<Block>,
    pub cost: u64,
    pub retrievable: bool,
}

pub struct Intended {
    pub tool: String,
    pub block: u32,
}

pub struct Used {
    pub id: String,
    pub tool: String,
    pub block: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decided {
    Template,
    Compaction,
    Turn,
}

pub struct Summarized {
    pub decision: Box<RawValue>,
    pub response: Box<RawValue>,
}

pub trait Extract: Send + Sync {
    fn blocks(&self, response: &RawValue) -> Result<Extracted, String>;
    fn response(&self, blocks: &[Block]) -> Result<Box<RawValue>, String>;
    fn intended(&self, blocks: &[Block], block: usize) -> Option<Intended>;
    fn native(&self, _blocks: &[Block], _block: usize) -> Option<Used> {
        None
    }
    fn tools(&self) -> Option<&[String]> {
        None
    }
    fn arguments(&self, input: &[u8]) -> Result<Vec<u8>, String> {
        Ok(input.to_vec())
    }
    fn unlisted_arguments(&self, native: &[u8]) -> Result<Vec<u8>, String> {
        self.arguments(native)
    }
    fn unlisted(&self, _id: &str, _tool: &str, _input: &[u8]) -> Result<Block, String> {
        Err("this backend keeps no tool use outside its tool list".to_owned())
    }
    fn result(&self, output: &RawValue) -> Result<(Status, Vec<u8>), String> {
        Ok((Status::Ok, output.get().as_bytes().to_vec()))
    }
    fn result_bytes<'a>(&self, output: &'a RawValue) -> Result<(Status, Cow<'a, [u8]>), String> {
        self.result(output).map(|(s, b)| (s, Cow::Owned(b)))
    }
    fn output(&self, _status: Status, bytes: &[u8]) -> Result<Box<RawValue>, String> {
        let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
        RawValue::from_string(text.to_owned()).map_err(|e| e.to_string())
    }
    fn content(&self, _output: &RawValue) -> Option<(Status, Vec<u8>)> {
        None
    }
    fn contained(&self, _status: Status, _bytes: &[u8]) -> Result<Box<RawValue>, String> {
        Err("this backend rebuilds no tool result from its content".to_owned())
    }
    fn recovered(&self, _output: &ToolOutput) -> Option<Box<RawValue>> {
        None
    }
    fn failed(&self, text: &str) -> Result<Box<RawValue>, String> {
        serde_json::value::to_raw_value(text).map_err(|e| e.to_string())
    }
    fn decided(&self, _decision: &RawValue) -> Decided {
        Decided::Template
    }
    fn settled_call(&self, _decision: &RawValue) -> Option<String> {
        None
    }
    fn clears_round(&self, _decision: &RawValue) -> bool {
        false
    }
    fn spliced(&self, _decision: &RawValue) -> Vec<Value> {
        Vec::new()
    }
    fn compaction(&self, _decision: &RawValue, _response: &RawValue) -> Result<Vec<u8>, String> {
        Err("this backend writes no compaction summary to a gate log".to_owned())
    }
    fn text(&self, block: &Block) -> Option<String> {
        match block {
            Block::Text(text) => Some(text.clone()),
            _ => None,
        }
    }
    fn summary(&self, _bytes: &[u8]) -> Result<Summarized, String> {
        Err("this backend rebuilds no compaction summary from a gate log".to_owned())
    }
}

const CONTENT: &str = "content";
const USAGE: &str = "usage";
const OUTPUT_TOKENS: &str = "output_tokens";
const INPUT_TOKENS: &str = "input_tokens";
const HEDGE_INPUT_TOKENS: &str = "hedge_input_tokens";
const COUNTED: [&str; 5] = [
    INPUT_TOKENS,
    "cache_read_input_tokens",
    "cache_creation_input_tokens",
    OUTPUT_TOKENS,
    HEDGE_INPUT_TOKENS,
];
const CREATED: [&str; 2] = ["ephemeral_5m_input_tokens", "ephemeral_1h_input_tokens"];
const KIND: &str = "type";
const TURN_DECISIONS: [&str; 6] = [
    "message", "admitted", "rendered", "splice", "carried", "indexed",
];

pub struct Messages {
    tools: Vec<String>,
}

#[must_use]
pub fn used(extract: &dyn Extract, blocks: &[Block], at: usize) -> Option<Used> {
    match blocks.get(at)? {
        Block::ToolUse { id, .. } => extract.intended(blocks, at).map(|i| Used {
            id: id.clone(),
            tool: i.tool,
            block: i.block,
        }),
        Block::Native(_) => extract.native(blocks, at),
        _ => None,
    }
}

impl Messages {
    #[must_use]
    pub const fn new(tools: Vec<String>) -> Self {
        Self { tools }
    }

    fn raw_block(&self, raw: &RawValue) -> Result<Block, String> {
        let fields: Fields<'_> = serde_json::from_str(raw.get()).map_err(|e| e.to_string())?;
        match fields.str_cow(KIND).as_deref() {
            Some("text") if fields.0.len() == 2 => fields
                .str("text")
                .map(Block::Text)
                .ok_or_else(|| "a text block has no text".to_owned()),
            Some("tool_use") => {
                let tool = fields
                    .str_cow("name")
                    .and_then(|n| self.tools.iter().position(|k| k == &*n).map(|i| i as u64));
                match (fields.str("id"), tool) {
                    (Some(id), Some(tool)) => Ok(Block::ToolUse {
                        id,
                        tool,
                        input: fields
                            .raw("input")
                            .map_or_else(|| b"null".to_vec(), |r| r.get().as_bytes().to_vec()),
                    }),
                    _ => Ok(Block::Native(raw.get().as_bytes().to_vec())),
                }
            }
            Some("thinking") => Ok(Block::Thinking {
                text: fields.str("thinking").unwrap_or_default(),
                signature: fields.str("signature").unwrap_or_default().into_bytes(),
            }),
            Some("redacted_thinking") => Ok(Block::Redacted(
                fields.str("data").unwrap_or_default().into_bytes(),
            )),
            _ => Ok(Block::Native(raw.get().as_bytes().to_vec())),
        }
    }
}

#[derive(serde::Deserialize)]
struct UnlistedUse<'a> {
    #[serde(borrow)]
    input: &'a RawValue,
}

#[derive(serde::Deserialize)]
struct NativeUse<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(default, borrow)]
    id: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    name: Option<Cow<'a, str>>,
}

struct Key<'a>(Cow<'a, str>);

impl<'de> Deserialize<'de> for Key<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visit;
        impl<'de> Visitor<'de> for Visit {
            type Value = Key<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object key")
            }
            fn visit_borrowed_str<E: serde::de::Error>(self, v: &'de str) -> Result<Key<'de>, E> {
                Ok(Key(Cow::Borrowed(v)))
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Key<'de>, E> {
                Ok(Key(Cow::Owned(v.to_owned())))
            }
        }
        deserializer.deserialize_str(Visit)
    }
}

struct Fields<'a>(Vec<(Cow<'a, str>, &'a RawValue)>);

impl<'a> Fields<'a> {
    fn raw(&self, name: &str) -> Option<&'a RawValue> {
        self.0.iter().find(|(k, _)| k == name).map(|(_, v)| *v)
    }

    fn str_cow(&self, name: &str) -> Option<Cow<'a, str>> {
        let raw = self.raw(name)?.get();
        let bytes = raw.as_bytes();
        if bytes.len() >= 2
            && bytes[0] == b'"'
            && bytes[bytes.len() - 1] == b'"'
            && !bytes[1..bytes.len() - 1].contains(&b'\\')
        {
            return Some(Cow::Borrowed(&raw[1..raw.len() - 1]));
        }
        serde_json::from_str::<String>(raw).ok().map(Cow::Owned)
    }

    fn str(&self, name: &str) -> Option<String> {
        self.str_cow(name).map(Cow::into_owned)
    }
}

impl<'de> Deserialize<'de> for Fields<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visit;
        impl<'de> Visitor<'de> for Visit {
            type Value = Fields<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a response envelope object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut fields = Vec::new();
                while let Some((Key(field), value)) = map.next_entry::<Key<'de>, &'de RawValue>()? {
                    fields.push((field, value));
                }
                Ok(Fields(fields))
            }
        }
        deserializer.deserialize_map(Visit)
    }
}

fn positive_u64(raw: &RawValue) -> Option<u64> {
    serde_json::from_str::<u64>(raw.get())
        .ok()
        .filter(|&n| n > 0)
}

fn counted(raw: &RawValue) -> Option<Map<String, Value>> {
    let fields = serde_json::from_str::<Fields<'_>>(raw.get()).ok()?;
    let (mut kept, mut cost) = (Map::new(), None);
    for (name, value) in fields.0 {
        if name == "cache_creation" {
            let created: Map<String, Value> = serde_json::from_str::<Fields<'_>>(value.get())
                .ok()
                .map(|f| {
                    f.0.into_iter()
                        .filter_map(|(k, v)| {
                            CREATED
                                .contains(&k.as_ref())
                                .then(|| positive_u64(v).map(|t| (k.into_owned(), t.into())))
                                .flatten()
                        })
                        .collect()
                })
                .unwrap_or_default();
            if !created.is_empty() {
                kept.insert(name.into_owned(), Value::Object(created));
            }
        } else if name == "estimated_cost" {
            cost = serde_json::from_str::<Value>(value.get())
                .ok()
                .filter(|c| !c.is_null());
        } else if COUNTED.contains(&name.as_ref())
            && let Some(tokens) = positive_u64(value)
        {
            kept.insert(name.into_owned(), tokens.into());
        }
    }
    if kept.contains_key(HEDGE_INPUT_TOKENS)
        && let Some(cost) = cost
    {
        kept.insert("estimated_cost".to_owned(), cost);
    }
    (!kept.is_empty()).then_some(kept)
}

struct Envelope<'a> {
    fields: &'a [(String, &'a RawValue)],
    usage: Option<&'a Map<String, Value>>,
}

impl Serialize for Envelope<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let len = self.fields.len() + usize::from(self.usage.is_some());
        let mut map = serializer.serialize_map(Some(len))?;
        for (name, value) in self.fields {
            map.serialize_entry(name, value)?;
        }
        if let Some(usage) = self.usage {
            map.serialize_entry(USAGE, usage)?;
        }
        map.end()
    }
}

struct Response<'a> {
    tools: &'a [String],
    envelope: Fields<'a>,
    content: &'a [Block],
}

impl Serialize for Response<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry(
            CONTENT,
            &Rendered {
                tools: self.tools,
                content: self.content,
            },
        )?;
        let mut usage = false;
        for (field, value) in &self.envelope.0 {
            if field == CONTENT {
                continue;
            }
            usage |= field == USAGE;
            map.serialize_entry(field, value)?;
        }
        if !usage {
            map.serialize_entry(USAGE, &json!({INPUT_TOKENS: 0_u64, OUTPUT_TOKENS: 0_u64}))?;
        }
        map.end()
    }
}

struct Rendered<'a> {
    tools: &'a [String],
    content: &'a [Block],
}

impl Serialize for Rendered<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.content.len()))?;
        for block in self.content {
            seq.serialize_element(&RenderedBlock {
                tools: self.tools,
                block,
            })?;
        }
        seq.end()
    }
}

struct RenderedBlock<'a> {
    tools: &'a [String],
    block: &'a Block,
}

fn raw<E: serde::ser::Error>(bytes: &[u8]) -> Result<&RawValue, E> {
    serde_json::from_slice(bytes).map_err(E::custom)
}

impl Serialize for RenderedBlock<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.block {
            Block::Text(text) => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry(KIND, "text")?;
                map.serialize_entry("text", text)?;
                map.end()
            }
            Block::ToolUse { id, tool, input } => {
                let name = usize::try_from(*tool)
                    .ok()
                    .and_then(|t| self.tools.get(t))
                    .ok_or_else(|| {
                        serde::ser::Error::custom("a tool_use block names a tool outside the table")
                    })?;
                let mut map = serializer.serialize_map(Some(4))?;
                map.serialize_entry(KIND, "tool_use")?;
                map.serialize_entry("id", id)?;
                map.serialize_entry("name", name)?;
                map.serialize_entry("input", raw::<S::Error>(input)?)?;
                map.end()
            }
            Block::Thinking { text, signature } => {
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry(KIND, "thinking")?;
                map.serialize_entry("thinking", text)?;
                map.serialize_entry("signature", &String::from_utf8_lossy(signature))?;
                map.end()
            }
            Block::Redacted(data) => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry(KIND, "redacted_thinking")?;
                map.serialize_entry("data", &String::from_utf8_lossy(data))?;
                map.end()
            }
            Block::Native(native) | Block::Retrieve(native) => {
                raw::<S::Error>(native)?.serialize(serializer)
            }
        }
    }
}

impl Extract for Messages {
    fn blocks(&self, response: &RawValue) -> Result<Extracted, String> {
        let envelope: Fields<'_> =
            serde_json::from_str(response.get()).map_err(|e| e.to_string())?;
        let (mut content_raw, mut usage_raw, mut rest) = (None, None, Vec::new());
        for (name, value) in envelope.0 {
            match name.as_ref() {
                CONTENT => content_raw = Some(value),
                USAGE => usage_raw = Some(value),
                _ => rest.push((name.into_owned(), value)),
            }
        }
        let content_raw =
            content_raw.ok_or_else(|| "a model response has no content array".to_owned())?;
        let content_blocks: Vec<&RawValue> =
            serde_json::from_str(content_raw.get()).map_err(|e| e.to_string())?;
        let usage = usage_raw.and_then(counted);
        let cost = usage_raw
            .and_then(|r| serde_json::from_str::<Fields<'_>>(r.get()).ok())
            .and_then(|f| f.raw(OUTPUT_TOKENS))
            .and_then(|v| serde_json::from_str(v.get()).ok())
            .unwrap_or_default();
        let mut blocks = Vec::with_capacity(content_blocks.len() + 1);
        blocks.push(Block::Native(
            serde_json::to_vec(&Envelope {
                fields: &rest,
                usage: usage.as_ref(),
            })
            .map_err(|e| e.to_string())?,
        ));
        for raw_block in content_blocks {
            blocks.push(self.raw_block(raw_block)?);
        }
        Ok(Extracted {
            blocks,
            cost,
            retrievable: false,
        })
    }

    fn response(&self, blocks: &[Block]) -> Result<Box<RawValue>, String> {
        let Some((Block::Native(envelope), content)) = blocks.split_first() else {
            return Err("a model output starts with no response envelope".to_owned());
        };
        let envelope: Fields<'_> = serde_json::from_slice(envelope).map_err(|e| e.to_string())?;
        serde_json::value::to_raw_value(&Response {
            tools: &self.tools,
            envelope,
            content,
        })
        .map_err(|e| e.to_string())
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

    fn unlisted_arguments(&self, native: &[u8]) -> Result<Vec<u8>, String> {
        let used: UnlistedUse<'_> = serde_json::from_slice(native)
            .map_err(|e| format!("an unlisted tool use holds no input: {e}"))?;
        Ok(used.input.get().as_bytes().to_vec())
    }

    fn unlisted(&self, id: &str, tool: &str, input: &[u8]) -> Result<Block, String> {
        let named = [tool.to_owned()];
        serde_json::to_vec(&RenderedBlock {
            tools: &named,
            block: &Block::ToolUse {
                id: id.to_owned(),
                tool: 0,
                input: input.to_vec(),
            },
        })
        .map(Block::Native)
        .map_err(|e| e.to_string())
    }

    fn native(&self, blocks: &[Block], block: usize) -> Option<Used> {
        let Block::Native(bytes) = blocks.get(block)? else {
            return None;
        };
        let block = u32::try_from(block.checked_sub(1)?).ok()?;
        let native: NativeUse<'_> = serde_json::from_slice(bytes).ok()?;
        (native.kind == "tool_use").then(|| {
            Some(Used {
                id: native.id?.into_owned(),
                tool: native.name?.into_owned(),
                block,
            })
        })?
    }

    fn decided(&self, decision: &RawValue) -> Decided {
        match serde_json::from_str::<Value>(decision.get()) {
            Ok(Value::String(tag)) if TURN_DECISIONS.contains(&tag.as_str()) => Decided::Turn,
            Ok(Value::Object(tagged)) if tagged.len() == 1 => {
                let Some((tag, body)) = tagged.into_iter().next() else {
                    return Decided::Template;
                };
                if tag == "compacting" {
                    if body.get("retained").and_then(Value::as_u64) == Some(0) {
                        Decided::Compaction
                    } else {
                        Decided::Turn
                    }
                } else if TURN_DECISIONS.contains(&tag.as_str()) {
                    Decided::Turn
                } else {
                    Decided::Template
                }
            }
            _ => Decided::Template,
        }
    }

    fn settled_call(&self, decision: &RawValue) -> Option<String> {
        let value: Value = serde_json::from_str(decision.get()).ok()?;
        let block = value.get("rendered")?;
        (block.get("type").and_then(Value::as_str) == Some("tool_result")).then(|| {
            block
                .get("tool_use_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })?
    }

    fn clears_round(&self, decision: &RawValue) -> bool {
        serde_json::from_str::<Value>(decision.get())
            .ok()
            .is_some_and(|v| v.get("splice").is_some())
    }

    fn content(&self, output: &RawValue) -> Option<(Status, Vec<u8>)> {
        let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(output.get()) else {
            return None;
        };
        if fields.len() != 2 {
            return None;
        }
        match (fields.get("content"), fields.get("is_error")) {
            (Some(Value::String(content)), Some(Value::Bool(error))) => Some((
                if *error { Status::Error } else { Status::Ok },
                content.clone().into_bytes(),
            )),
            _ => None,
        }
    }

    fn contained(&self, status: Status, bytes: &[u8]) -> Result<Box<RawValue>, String> {
        let content = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
        serde_json::value::to_raw_value(
            &json!({"content": content, "is_error": status == Status::Error}),
        )
        .map_err(|e| e.to_string())
    }

    fn compaction(&self, decision: &RawValue, response: &RawValue) -> Result<Vec<u8>, String> {
        serde_json::to_vec(&(decision, response)).map_err(|e| e.to_string())
    }

    fn summary(&self, bytes: &[u8]) -> Result<Summarized, String> {
        let (decision, response): (Box<RawValue>, Box<RawValue>) =
            serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        Ok(Summarized { decision, response })
    }
}
