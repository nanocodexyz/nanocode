use std::{collections::BTreeMap, fmt, sync::Arc};

use crate::client::{
    ContentItem, FunctionOutputBody, FunctionOutputContent, MessageRole, ResponseItem,
};

use super::compaction::estimate_item_tokens;

const STATE_OPEN: &str = "<working_state>";
const STATE_CLOSE: &str = "</working_state>";
const ELIDED_OUTPUT: &str = "[output elided by the working state budget";
const ELIDED_INPUT: &str = "[input elided by the working state budget";
const EXIT_MARKER: &str = "Process exited with code ";
const PATCH_MARKERS: [&str; 3] = ["*** Add File: ", "*** Update File: ", "*** Delete File: "];
const FILES_PREFIX: &str = "Files patched: ";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WorkingStatePolicy {
    budget_tokens: u64,
    retain_tokens: u64,
}

#[derive(Debug, Eq, PartialEq)]
pub enum WorkingStatePolicyError {
    ZeroBudget,
    RetainAboveBudget {
        budget_tokens: u64,
        retain_tokens: u64,
    },
}

impl fmt::Display for WorkingStatePolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroBudget => f.write_str("the working state budget must be above zero"),
            Self::RetainAboveBudget {
                budget_tokens,
                retain_tokens,
            } => write!(
                f,
                "the working state keeps {retain_tokens} tokens of tool output, more than its budget of {budget_tokens}"
            ),
        }
    }
}

impl std::error::Error for WorkingStatePolicyError {}

impl WorkingStatePolicy {
    pub const fn new(
        budget_tokens: u64,
        retain_tokens: u64,
    ) -> Result<Self, WorkingStatePolicyError> {
        if budget_tokens == 0 {
            return Err(WorkingStatePolicyError::ZeroBudget);
        }
        if retain_tokens > budget_tokens {
            return Err(WorkingStatePolicyError::RetainAboveBudget {
                budget_tokens,
                retain_tokens,
            });
        }
        Ok(Self {
            budget_tokens,
            retain_tokens,
        })
    }

    #[must_use]
    pub const fn budget_tokens(self) -> u64 {
        self.budget_tokens
    }

    #[must_use]
    pub const fn retain_tokens(self) -> u64 {
        self.retain_tokens
    }
}

#[derive(Debug, Default, Eq, PartialEq)]
pub struct WorkingStateReport {
    pub elided_outputs: Vec<Box<str>>,
    pub elided_inputs: Vec<Box<str>>,
    pub tokens_before: u64,
    pub tokens_after: u64,
}

#[must_use]
pub fn apply(
    items: &[ResponseItem],
    policy: WorkingStatePolicy,
) -> Option<(Vec<ResponseItem>, WorkingStateReport)> {
    let live: Vec<_> = items
        .iter()
        .enumerate()
        .filter(|(_, i)| output_call_id(i).is_some() && !output_text(i).starts_with(ELIDED_OUTPUT))
        .map(|(idx, i)| (idx, estimate_item_tokens(i)))
        .collect();
    let mut live_tokens: u64 = live.iter().map(|(_, t)| t).sum();
    if live_tokens <= policy.budget_tokens {
        return None;
    }
    let calls: BTreeMap<_, _> = items
        .iter()
        .enumerate()
        .filter_map(|(idx, i)| match i {
            ResponseItem::FunctionCall { call_id, .. }
            | ResponseItem::CustomToolCall { call_id, .. } => Some((call_id.as_ref(), idx)),
            _ => None,
        })
        .collect();
    let tokens_before: u64 = items.iter().map(estimate_item_tokens).sum();
    let mut report = WorkingStateReport::default();
    let mut elided = Vec::new();
    for (idx, tokens) in live {
        if live_tokens <= policy.retain_tokens {
            break;
        }
        live_tokens -= tokens;
        elided.push(idx);
    }
    let mut history = items.to_vec();
    let mut results = Vec::new();
    for &idx in &elided {
        let Some(id) = output_call_id(&items[idx]) else {
            continue;
        };
        let exit = exit_code(&output_text(&items[idx]));
        let call = calls.get(id).map(|&c| &items[c]);
        results.push(format!(
            "- {} -> {}",
            call.map_or_else(|| "tool call".to_owned(), describe_call),
            exit.map_or_else(|| "completed".to_owned(), |c| format!("exit {c}"))
        ));
        if let ResponseItem::FunctionCallOutput { output, .. }
        | ResponseItem::CustomToolCallOutput { output, .. } = &mut history[idx]
        {
            *output = FunctionOutputBody::Text(Arc::from(format!(
                "{ELIDED_OUTPUT}: {} tokens, {}; see <working_state>]",
                estimate_item_tokens(&items[idx]),
                exit.map_or_else(|| "no exit code".to_owned(), |c| format!("exit {c}"))
            )));
        }
        report.elided_outputs.push(id.into());
        if let Some(&c) = calls.get(id) {
            let files = patched_files(call_text(&items[c]));
            let stub = format!(
                "{ELIDED_INPUT}: {} tokens{}]",
                estimate_item_tokens(&items[c]),
                if files.is_empty() {
                    String::new()
                } else {
                    format!("; patched {}", files.join(", "))
                }
            );
            if let ResponseItem::CustomToolCall { input, .. } = &mut history[c]
                && !input.starts_with(ELIDED_INPUT)
                && input.len() > stub.len()
            {
                *input = stub.into();
                report.elided_inputs.push(id.into());
            }
        }
    }
    let (mut previous, mut files) = (Vec::new(), Vec::new());
    for text in history.iter().filter_map(state_text) {
        for line in text.lines() {
            if line.starts_with("- ") {
                previous.push(line.to_owned());
            } else if let Some(rest) = line.strip_prefix(FILES_PREFIX) {
                files.extend(rest.split(", ").map(str::to_owned));
            }
        }
    }
    for item in items {
        for file in patched_files(call_text(item)) {
            if !files.contains(&file) {
                files.push(file);
            }
        }
    }
    let last_elided = elided.last().copied().unwrap_or_default();
    let mut rebuilt = Vec::with_capacity(history.len() + 1);
    for (idx, item) in history.into_iter().enumerate() {
        if state_text(&item).is_none() {
            rebuilt.push(item);
        }
        if idx == last_elided {
            let mut text = format!(
                "{STATE_OPEN}\nOlder tool results and large tool inputs above were elided to keep the context within its budget. Files on disk are unchanged; rerun a command or read a file to see it again.\n"
            );
            if !files.is_empty() {
                text.push_str(FILES_PREFIX);
                text.push_str(&files.join(", "));
                text.push('\n');
            }
            text.push_str("Elided results (call -> outcome):\n");
            for line in previous.iter().chain(&results) {
                text.push_str(line);
                text.push('\n');
            }
            text.push_str(STATE_CLOSE);
            rebuilt.push(ResponseItem::message(
                MessageRole::Developer,
                [ContentItem::input_text(text)],
            ));
        }
    }
    report.tokens_before = tokens_before;
    report.tokens_after = rebuilt.iter().map(estimate_item_tokens).sum();
    Some((rebuilt, report))
}

fn state_text(item: &ResponseItem) -> Option<&str> {
    let ResponseItem::Message {
        role: MessageRole::Developer,
        content,
        ..
    } = item
    else {
        return None;
    };
    match content.as_slice() {
        [ContentItem::InputText { text }]
            if text.starts_with(STATE_OPEN) && text.ends_with(STATE_CLOSE) =>
        {
            Some(text)
        }
        _ => None,
    }
}

fn output_call_id(item: &ResponseItem) -> Option<&str> {
    match item {
        ResponseItem::FunctionCallOutput { call_id, .. }
        | ResponseItem::CustomToolCallOutput { call_id, .. } => Some(call_id),
        _ => None,
    }
}

fn output_text(item: &ResponseItem) -> String {
    let (ResponseItem::FunctionCallOutput { output, .. }
    | ResponseItem::CustomToolCallOutput { output, .. }) = item
    else {
        return String::new();
    };
    match output {
        FunctionOutputBody::Text(text) => text.to_string(),
        FunctionOutputBody::Content(c) => c
            .iter()
            .filter_map(|p| match p {
                FunctionOutputContent::InputText { text } => Some(&**text),
                _ => None,
            })
            .collect(),
    }
}

fn call_text(item: &ResponseItem) -> &str {
    match item {
        ResponseItem::FunctionCall { arguments, .. } => arguments,
        ResponseItem::CustomToolCall { input, .. } => input,
        _ => "",
    }
}

fn describe_call(item: &ResponseItem) -> String {
    let (name, text) = match item {
        ResponseItem::FunctionCall {
            name, arguments, ..
        } => {
            let cmd = serde_json::from_str::<serde_json::Value>(arguments)
                .ok()
                .and_then(|v| v.get("cmd")?.as_str().map(str::to_owned));
            (name, cmd.unwrap_or_else(|| arguments.to_string()))
        }
        ResponseItem::CustomToolCall { name, input, .. } => (name, input.to_string()),
        _ => return "tool call".to_owned(),
    };
    let line = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or_default()
        .trim();
    let preview: String = line.chars().take(160).collect();
    if preview.len() < line.len() {
        format!("{name}: {preview}…")
    } else {
        format!("{name}: {preview}")
    }
}

fn exit_code(text: &str) -> Option<i64> {
    let start = text.rfind(EXIT_MARKER)? + EXIT_MARKER.len();
    text[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '-')
        .collect::<String>()
        .parse()
        .ok()
}

fn patched_files(text: &str) -> Vec<String> {
    let mut files = Vec::new();
    for marker in PATCH_MARKERS {
        for (start, _) in text.match_indices(marker) {
            let rest = &text[start + marker.len()..];
            let end = rest
                .find(['\n', '\r', '"', '\'', '`'])
                .map_or(rest.len(), |e| e.min(rest.find("\\n").unwrap_or(e)));
            let file = rest[..end].trim();
            if !file.is_empty() && !files.iter().any(|k| k == file) {
                files.push(file.to_owned());
            }
        }
    }
    files
}
