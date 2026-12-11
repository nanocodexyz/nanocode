use nanocode_digest::blake3;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

pub const OBJECT_PREFIX: &str = "b3:";
const HEX_LEN: usize = 64;
const SHORT_HEX_LEN: usize = 8;
const PREVIEW_MAX_CHARS: usize = 72;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PageId(String);

impl PageId {
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let digest = blake3(bytes);
        let hex = digest.to_hex();
        let mut id = String::with_capacity(OBJECT_PREFIX.len() + HEX_LEN);
        id.push_str(OBJECT_PREFIX);
        id.push_str(hex.as_str());
        assert_eq!(id.len(), OBJECT_PREFIX.len() + HEX_LEN);
        Self(id)
    }

    pub fn parse(raw: &str) -> Result<Self, ContextError> {
        let Some(hex) = raw.strip_prefix(OBJECT_PREFIX) else {
            return Err(ContextError::PageNotFound(raw.to_owned()));
        };
        if hex.len() != HEX_LEN
            || !hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(ContextError::PageNotFound(raw.to_owned()));
        }
        Ok(Self(raw.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn short(&self) -> &str {
        let end = (OBJECT_PREFIX.len() + SHORT_HEX_LEN).min(self.0.len());
        &self.0[..end]
    }
}

impl fmt::Display for PageId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageKind {
    SystemPrompt,
    ToolDescriptorSet,
    UserMessage,
    AssistantMessage,
    ToolResult,
    CompactionSummary,
}

impl PageKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SystemPrompt => "system_prompt",
            Self::ToolDescriptorSet => "tool_descriptor_set",
            Self::UserMessage => "user_message",
            Self::AssistantMessage => "assistant_message",
            Self::ToolResult => "tool_result",
            Self::CompactionSummary => "compaction_summary",
        }
    }
}

impl fmt::Display for PageKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PinScope {
    Harness,
    Agent,
}

impl PinScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Harness => "harness",
            Self::Agent => "agent",
        }
    }
}

impl fmt::Display for PinScope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pin {
    pub scope: PinScope,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinEntry {
    pub index: Option<u32>,
    pub object_id: PageId,
    pub scope: PinScope,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageInput {
    pub kind: PageKind,
    pub data: Value,
    pub preview: Option<String>,
    pub est_tokens: Option<u64>,
    pub tool_call_ids: Vec<String>,
    pub tool_result_for: Option<String>,
    pub pin: Option<Pin>,
}

impl PageInput {
    pub const fn new(kind: PageKind, data: Value) -> Self {
        Self {
            kind,
            data,
            preview: None,
            est_tokens: None,
            tool_call_ids: Vec::new(),
            tool_result_for: None,
            pin: None,
        }
    }

    pub fn with_preview(mut self, preview: impl Into<String>) -> Self {
        self.preview = Some(preview.into());
        self
    }

    pub const fn with_est_tokens(mut self, est_tokens: u64) -> Self {
        self.est_tokens = Some(est_tokens);
        self
    }

    pub fn with_tool_call_ids(mut self, ids: Vec<String>) -> Self {
        self.tool_call_ids = ids;
        self
    }

    pub fn with_tool_result_for(mut self, call_id: impl Into<String>) -> Self {
        self.tool_result_for = Some(call_id.into());
        self
    }

    pub fn with_pin(mut self, scope: PinScope, reason: impl Into<String>) -> Self {
        self.pin = Some(Pin {
            scope,
            reason: reason.into(),
        });
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page {
    pub object_id: PageId,
    pub kind: PageKind,
    pub est_tokens: u64,
    pub preview: String,
    pub tool_call_ids: Vec<String>,
    pub tool_result_for: Option<String>,
    pub data: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionRecord {
    pub summary_id: PageId,
    pub replaced_object_ids: Vec<PageId>,
    pub est_tokens_before: u64,
    pub est_tokens_after: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextSnapshot {
    pub est_tokens: u64,
    pub compaction_count: u32,
    pub object_count: u32,
    pub pages: Vec<Page>,
    pub pins: Vec<PinEntry>,
    pub compactions: Vec<CompactionRecord>,
    pub outputs: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PageRef {
    Index(u32),
    ObjectId(String),
}

impl PageRef {
    pub fn parse(raw: &str) -> Result<Self, ContextError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ContextError::PageNotFound(raw.to_owned()));
        }
        if let Ok(index) = trimmed.parse::<u32>() {
            return Ok(Self::Index(index));
        }
        if trimmed.starts_with(OBJECT_PREFIX) {
            return Ok(Self::ObjectId(trimmed.to_owned()));
        }
        Err(ContextError::PageNotFound(raw.to_owned()))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndexRange {
    pub start: u32,
    pub end: u32,
}

impl IndexRange {
    pub fn new(start: u32, end: u32) -> Result<Self, ContextError> {
        if start > end {
            return Err(ContextError::InvalidRange(format!("{start}..{end}")));
        }
        Ok(Self { start, end })
    }

    pub fn parse(raw: &str) -> Result<Self, ContextError> {
        let trimmed = raw.trim();
        if let Some((left, right)) = trimmed.split_once("..=") {
            return parse_bounds(left, right, trimmed);
        }
        if let Some((left, right)) = trimmed.split_once("..") {
            return parse_bounds(left, right, trimmed);
        }
        if trimmed.contains(',') {
            return parse_comma_list(trimmed);
        }
        let single = trimmed
            .parse::<u32>()
            .map_err(|_| ContextError::InvalidRange(trimmed.to_owned()))?;
        Self::new(single, single)
    }
}

fn parse_bounds(left: &str, right: &str, raw: &str) -> Result<IndexRange, ContextError> {
    let start = left
        .trim()
        .parse::<u32>()
        .map_err(|_| ContextError::InvalidRange(raw.to_owned()))?;
    let end = right
        .trim()
        .parse::<u32>()
        .map_err(|_| ContextError::InvalidRange(raw.to_owned()))?;
    IndexRange::new(start, end)
}

fn parse_comma_list(raw: &str) -> Result<IndexRange, ContextError> {
    let mut indices = Vec::new();
    for part in raw.split(',') {
        let idx = part
            .trim()
            .parse::<u32>()
            .map_err(|_| ContextError::InvalidRange(raw.to_owned()))?;
        indices.push(idx);
    }
    if indices.is_empty() {
        return Err(ContextError::InvalidRange(raw.to_owned()));
    }
    indices.sort_unstable();
    indices.dedup();
    let first = indices[0];
    let last = indices[indices.len() - 1];
    let span = last.saturating_sub(first).saturating_add(1);
    if usize::try_from(span).ok() != Some(indices.len()) {
        return Err(ContextError::InvalidRange(raw.to_owned()));
    }
    IndexRange::new(first, last)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContextError {
    InvalidRange(String),
    OutOfBounds {
        index: u32,
        len: u32,
    },
    PageNotFound(String),
    AmbiguousPrefix(String),
    PinnedPage {
        index: u32,
        object_id: PageId,
        scope: PinScope,
    },
    HarnessPinImmutable(PageId),
    SplitToolPair {
        call_id: String,
    },
    NotACompaction(PageId),
    CompactionNotAtTip(PageId),
    EmptySummary,
    InvalidOutputName(String),
    DuplicateOutput(String),
    InvalidControlCommand(String),
}

impl fmt::Display for ContextError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRange(raw) => write!(formatter, "invalid component range: {raw}"),
            Self::OutOfBounds { index, len } => {
                write!(
                    formatter,
                    "page index {index} out of bounds (active len {len})"
                )
            }
            Self::PageNotFound(raw) => write!(formatter, "page not found: {raw}"),
            Self::AmbiguousPrefix(prefix) => {
                write!(formatter, "ambiguous object id prefix: {prefix}")
            }
            Self::PinnedPage {
                index,
                object_id,
                scope,
            } => write!(
                formatter,
                "cannot compact {scope}-pinned page at index {index} ({object_id})"
            ),
            Self::HarnessPinImmutable(id) => {
                write!(
                    formatter,
                    "cannot unpin or downgrade harness-pinned page {id}"
                )
            }
            Self::SplitToolPair { call_id } => {
                write!(
                    formatter,
                    "compaction range splits tool call pair {call_id}"
                )
            }
            Self::NotACompaction(id) => write!(formatter, "page {id} is not a compaction summary"),
            Self::CompactionNotAtTip(id) => {
                write!(
                    formatter,
                    "compaction {id} is buried under a later compaction"
                )
            }
            Self::EmptySummary => formatter.write_str("compaction summary must not be empty"),
            Self::InvalidOutputName(name) => write!(formatter, "invalid output name: {name}"),
            Self::DuplicateOutput(name) => write!(formatter, "output already exists: {name}"),
            Self::InvalidControlCommand(cmd) => write!(formatter, "invalid control command: {cmd}"),
        }
    }
}

impl std::error::Error for ContextError {}

pub(crate) fn estimate_tokens(bytes: &[u8]) -> u64 {
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    len.saturating_add(3) / 4
}

pub(crate) fn derive_preview(data: &Value) -> String {
    let raw = match data {
        Value::String(text) => text.clone(),
        Value::Object(map) => map
            .get("content")
            .or_else(|| map.get("summary"))
            .or_else(|| map.get("message").and_then(|msg| msg.get("content")))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| data.to_string()),
        _ => data.to_string(),
    };
    sanitize_preview(&raw)
}

pub(crate) fn sanitize_preview(raw: &str) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut prev_space = false;
    for ch in raw.chars() {
        let mapped = if ch.is_whitespace() { ' ' } else { ch };
        if mapped == ' ' {
            if prev_space || out.is_empty() {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        if count >= PREVIEW_MAX_CHARS {
            out.push_str("...");
            break;
        }
        out.push(mapped);
        count += 1;
    }
    out
}
