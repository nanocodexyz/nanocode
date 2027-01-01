use std::time::{Duration, SystemTime};

use super::context::{
    ContextSnapshot, HOST_INSTRUCTIONS_ID_PREFIX, dev_input_text, permissions_instructions,
};
use crate::NanocodeError;
use crate::client::{
    ModelConfig, PersistentTurnBudget, Prompt, PromptMessageRole, Thinking,
    responses::{
        ContentItem, FunctionOutputBody, FunctionOutputContent as F, MessageRole, ResponseItem,
    },
};
use crate::sim::{Mutation, mutated};
use nanocode_code_mode::contract::{ToolOutputBody, ToolOutputContent as T};
use nanocode_tool_host::Tools;
use serde_json::Value;

fn dev_msg(text: impl Into<String>) -> ResponseItem {
    ResponseItem::message(
        MessageRole::Developer,
        [ContentItem::input_text(text.into())],
    )
}

pub(in crate::model) fn task_input(
    config: &ModelConfig,
    thinking: Thinking,
    prompt: &Prompt,
    user_content: Vec<ContentItem>,
    context: &ContextSnapshot,
    has_subagents: bool,
) -> Vec<ResponseItem> {
    let mut input = vec![
        developer_context(config, thinking, has_subagents),
        context.full_item(),
    ];
    input.extend(prompt_messages(prompt, user_content));
    input
}

pub(crate) fn prompt_messages(
    prompt: &Prompt,
    user_content: Vec<ContentItem>,
) -> Vec<ResponseItem> {
    let mut input = Vec::with_capacity(prompt.transcript().len() + 1);
    input.extend(prompt.transcript().iter().map(|m| {
        let (role, part) = match m.role() {
            PromptMessageRole::User => (MessageRole::User, ContentItem::input_text(m.content())),
            PromptMessageRole::Assistant => (
                MessageRole::Assistant,
                ContentItem::output_text(m.content()),
            ),
        };
        ResponseItem::message(role, [part])
    }));
    let user_content = if crate::formats::input_files_written() {
        user_content
    } else {
        user_content
            .into_iter()
            .map(|item| match item {
                ContentItem::InputFile { filename, .. } => ContentItem::input_text(format!(
                    "Codex does not support inline document input yet; document {} was not sent to the model.",
                    filename.as_deref().unwrap_or("attachment")
                )),
                item => item,
            })
            .collect()
    };
    input.push(ResponseItem::message(MessageRole::User, user_content));
    input
}

pub(in crate::model) fn turn_aborted() -> ResponseItem {
    context_notice(concat!(
        "<turn_aborted>\n",
        "The user interrupted the previous turn on purpose. Any running unified exec ",
        "processes may still be running in the background. If any tools/commands were ",
        "aborted, they may have partially executed.\n",
        "</turn_aborted>"
    ))
}

pub(in crate::model) const fn empty_response(tools: &Tools) -> &'static str {
    if tools.exposure().is_available_in_code_mode() {
        "<empty_response>\nYour last response had no message and no exec call, so nothing happened. Continue the task: call exec, or reply with your final message.\n</empty_response>"
    } else {
        "<empty_response>\nYour last response had no message and no tool call, so nothing happened. Continue the task: call a tool, or reply with your final message.\n</empty_response>"
    }
}

pub(in crate::model) fn context_notice(text: &str) -> ResponseItem {
    ResponseItem::message(MessageRole::User, [ContentItem::input_text(text)])
}

const EXPLICIT_MULTI_AGENT: &str = concat!(
    "<multi_agent_mode>",
    "Any earlier instruction enabling proactive multi-agent delegation no longer applies. ",
    "Do not spawn sub-agents unless the user or applicable AGENTS.md/skill instructions ",
    "explicitly ask for sub-agents, delegation, or parallel agent work.",
    "</multi_agent_mode>"
);
const PROACTIVE_MULTI_AGENT: &str = concat!(
    "<multi_agent_mode>",
    "Proactive multi-agent delegation is active. Any earlier developer instruction requiring ",
    "an explicit user request before spawning sub-agents no longer applies. This mode remains ",
    "active until a later multi-agent mode developer message changes it. User requests override ",
    "this hint.\n\n",
    "If at any point you can parallelize work by delegating tasks to another agent (no matter ",
    "if you are root or subagent), you should do so using collaboration tools if it could save ",
    "time or improve quality.",
    "</multi_agent_mode>"
);
pub(in crate::model) const MULTI_AGENT_MODES: [&str; 2] =
    [EXPLICIT_MULTI_AGENT, PROACTIVE_MULTI_AGENT];

const PERSISTENT_MODE_REPLACEMENT: &str = "These persistent-mode instructions replace all previously provided persistent-mode instructions.";
const PERSISTENT_MODE_REMOVAL: &str =
    "The previously provided persistent-mode instructions no longer apply.";
pub(in crate::model) const PERSISTENT_MODE_OPEN: &str = "<persistent_mode>\n";
pub(in crate::model) const PERSISTENT_MODE_CLOSE: &str = "\n</persistent_mode>";

pub(in crate::model) fn persistent_mode_instructions(
    config: &ModelConfig,
    thinking: Thinking,
) -> Option<String> {
    (thinking == Thinking::Persistent).then(|| {
        ModelConfig::persistent_instructions(config.model).map(|s| {
            s.trim()
                .replace("{{ approval_request_channel }}", "")
                .replace(
                    "{{ async_message_tool }}",
                    "functions.send_user_message_async",
                )
        })
    })?
}

pub(in crate::model) fn persistent_mode_update(
    previous: Option<&str>,
    current: Option<&str>,
) -> Option<ResponseItem> {
    let body = match (previous, current) {
        (p, c) if p == c => return None,
        (Some(_), None) => PERSISTENT_MODE_REMOVAL.to_owned(),
        (Some(_), Some(c)) => format!("{PERSISTENT_MODE_REPLACEMENT}\n\n{c}"),
        (None, Some(c)) => c.to_owned(),
        (None, None) => return None,
    };
    Some(dev_msg(format!(
        "{PERSISTENT_MODE_OPEN}{body}{PERSISTENT_MODE_CLOSE}"
    )))
}

const BUDGET_OPEN: &str = "<developer_instructions>";
const BUDGET_CLOSE: &str = "</developer_instructions>";
const BUDGET_RENEWAL: &str = " This replaces the previous task deadline.";
const BUDGET_REMOVAL: &str = "The previous reasoning budget and deadline no longer apply.";
const DEADLINE_PH: &str = "{{ deadline }}";
const UTC_SUFFIX: &str = " UTC";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BudgetPhase {
    Start,
    Continue,
    Compact,
}

fn is_budget_block(text: &str, budget: &PersistentTurnBudget) -> bool {
    let Some(body) = text.strip_prefix(BUDGET_OPEN) else {
        return text == BUDGET_REMOVAL;
    };
    if body.starts_with(&budget.instructions) {
        return true;
    }
    if let Some(msg) = body.strip_suffix(BUDGET_CLOSE) {
        return msg.ends_with(BUDGET_RENEWAL);
    }
    body.rsplit_once("\n\n").is_some_and(|(head, msg)| {
        head.ends_with(BUDGET_CLOSE)
            && budget
                .deadline_template
                .split_once(DEADLINE_PH)
                .is_some_and(|(p, _)| msg.starts_with(p))
    })
}

fn visible_budget<'a>(
    budget: &PersistentTurnBudget,
    history: impl Iterator<Item = &'a ResponseItem>,
) -> crate::Result<Option<SystemTime>> {
    let latest = history
        .filter_map(dev_input_text)
        .filter(|t| is_budget_block(t, budget))
        .last();
    let Some(text) = latest.filter(|t| *t != BUDGET_REMOVAL) else {
        return Ok(None);
    };
    let msg = text
        .strip_prefix(BUDGET_OPEN)
        .and_then(|t| t.strip_suffix(BUDGET_CLOSE))
        .and_then(|t| t.strip_suffix(BUDGET_RENEWAL))
        .or_else(|| {
            text.rsplit_once(&format!("{BUDGET_CLOSE}\n\n"))
                .map(|(_, m)| m)
        })
        .ok_or_else(|| {
            NanocodeError::InvalidCheckpoint("persistent turn budget message is unreadable".into())
        })?;
    let invalid =
        || NanocodeError::InvalidCheckpoint("persistent task deadline is unreadable".into());
    let (prefix, suffix) = budget
        .deadline_template
        .split_once(DEADLINE_PH)
        .ok_or_else(invalid)?;
    let stamp = msg
        .strip_prefix(prefix)
        .and_then(|m| m.strip_suffix(suffix))
        .and_then(|m| m.strip_suffix(UTC_SUFFIX))
        .ok_or_else(invalid)?;
    nanocode_platform::parse_utc_date_time(stamp)
        .ok_or_else(invalid)
        .map(Some)
}

pub fn persistent_budget_update<'a>(
    budget: &PersistentTurnBudget,
    active: bool,
    history: impl Iterator<Item = &'a ResponseItem>,
    phase: BudgetPhase,
    now: SystemTime,
) -> crate::Result<Option<ResponseItem>> {
    let previous = visible_budget(budget, history)?;
    if !active {
        return Ok(
            (phase != BudgetPhase::Compact && previous.is_some()).then(|| dev_msg(BUDGET_REMOVAL))
        );
    }
    let span = Duration::from_secs(u64::from(budget.budget_seconds));
    let previous = previous.filter(|_| phase != BudgetPhase::Start);
    let visible = previous.is_some() && phase == BudgetPhase::Continue;
    let deadline = match previous {
        None => now + span,
        Some(dl) => {
            let due = budget
                .effective_refresh_interval_seconds()
                .zip(dl.checked_sub(span))
                .is_some_and(|(r, start)| now >= start + Duration::from_secs(u64::from(r)));
            if due {
                now + span
            } else if visible {
                return Ok(None);
            } else {
                dl
            }
        }
    };
    let msg = budget.deadline_template.replace(
        DEADLINE_PH,
        &format!("{}{UTC_SUFFIX}", nanocode_platform::utc_date_time(deadline)),
    );
    let text = if visible {
        format!("{BUDGET_OPEN}{msg}{BUDGET_RENEWAL}{BUDGET_CLOSE}")
    } else {
        format!(
            "{BUDGET_OPEN}{}{BUDGET_CLOSE}\n\n{msg}",
            budget.instructions
        )
    };
    Ok(Some(dev_msg(text)))
}

pub(in crate::model) fn is_persistent_message(text: &str) -> bool {
    (text.starts_with(PERSISTENT_MODE_OPEN) && text.ends_with(PERSISTENT_MODE_CLOSE))
        || text.starts_with(BUDGET_OPEN)
        || text == BUDGET_REMOVAL
}

pub(in crate::model) fn visible_persistent_mode(text: &str) -> Option<Option<String>> {
    if let Some(section) = text
        .strip_prefix(PERSISTENT_MODE_OPEN)
        .and_then(|t| t.strip_suffix(PERSISTENT_MODE_CLOSE))
    {
        return Some((section != PERSISTENT_MODE_REMOVAL).then(|| {
            section
                .strip_prefix(PERSISTENT_MODE_REPLACEMENT)
                .and_then(|s| s.strip_prefix("\n\n"))
                .unwrap_or(section)
                .to_owned()
        }));
    }
    let tail = text.strip_prefix(&permissions_instructions())?;
    Some(
        tail.strip_suffix(PERSISTENT_MODE_CLOSE)
            .and_then(|t| t.rsplit_once(&format!("\n\n{PERSISTENT_MODE_OPEN}")))
            .map(|(_, s)| s.to_owned()),
    )
}

pub(in crate::model) fn developer_context(
    config: &ModelConfig,
    thinking: Thinking,
    has_subagents: bool,
) -> ResponseItem {
    let mut text = format!(
        "{}\n\n{}",
        permissions_instructions(),
        config.host_instructions()
    )
    .trim_end()
    .to_owned();
    if has_subagents {
        text.push_str("\n\n");
        text.push_str(match thinking {
            Thinking::Ultra => PROACTIVE_MULTI_AGENT,
            _ => EXPLICIT_MULTI_AGENT,
        });
    }
    if let Some(instructions) = persistent_mode_instructions(config, thinking) {
        text.push_str("\n\n");
        text.push_str(PERSISTENT_MODE_OPEN);
        text.push_str(&instructions);
        text.push_str(PERSISTENT_MODE_CLOSE);
    }
    dev_msg(text)
}

#[doc(hidden)]
pub fn developer_context_for_sim(config: &ModelConfig, has_subagents: bool) -> ResponseItem {
    developer_context(config, config.thinking, has_subagents)
}

pub(in crate::model) fn host_context(instructions: String) -> ResponseItem {
    let mut item = dev_msg(instructions);
    item.set_id(Some(
        format!(
            "{HOST_INSTRUCTIONS_ID_PREFIX}{}",
            nanocode_platform::uuid_v7()
        )
        .into(),
    ));
    item
}

pub(crate) const UNKNOWN_OUTCOME: &str = "Tool execution interrupted by a host crash; outcome unknown. Do not assume it did not run or automatically repeat it.";
pub(crate) const CANCELLED_UNKNOWN: &str = "Tool execution interrupted; outcome unknown. Do not assume it did not run or automatically repeat it.";

pub(crate) fn custom_tool_output(call_id: String, output: ToolOutputBody) -> ResponseItem {
    ResponseItem::custom_tool_output(call_id, None, function_output(output))
}

pub(in crate::model) fn custom_tool_notification(call_id: String, text: String) -> ResponseItem {
    ResponseItem::custom_tool_output(
        call_id,
        Some("exec".to_owned()),
        FunctionOutputBody::Text(std::sync::Arc::from(text)),
    )
}

pub(crate) fn function_tool_output(call_id: String, output: ToolOutputBody) -> ResponseItem {
    ResponseItem::function_call_output(call_id, function_output(output))
}

pub(crate) fn tool_search_output(call_id: String, tools: Vec<Value>) -> ResponseItem {
    ResponseItem::ToolSearchOutput {
        id: None,
        call_id: Some(call_id.into_boxed_str()),
        status: "completed".into(),
        execution: "client".into(),
        tools: tools.into_iter().map(Into::into).collect(),
        internal_chat_message_metadata_passthrough: None,
    }
}

pub(crate) fn function_output(output: ToolOutputBody) -> FunctionOutputBody {
    match output {
        ToolOutputBody::Text(text) => FunctionOutputBody::Text(std::sync::Arc::from(text)),
        ToolOutputBody::Content(content) => FunctionOutputBody::Content(
            content
                .into_iter()
                .map(|item| match item {
                    T::InputText { text } => F::InputText {
                        text: text.into_boxed_str(),
                    },
                    T::InputImage { image_url, detail } => F::InputImage {
                        image_url: image_url.into_boxed_str(),
                        detail: Some(detail),
                    },
                    T::InputImageFile { file_id, detail } => F::InputImageFile {
                        file_id: file_id.into_boxed_str(),
                        detail: Some(detail),
                    },
                    T::InputAudio { .. } => F::InputText {
                        text: "[audio omitted: Codex function call outputs carry text and images]"
                            .into(),
                    },
                    T::InputFile { .. } if !crate::formats::input_files_written() => F::InputText {
                        text:
                            "[document omitted: Codex function call outputs carry text and images]"
                                .into(),
                    },
                    T::InputFile { .. } if mutated(Mutation::ToolFileOmitted) => F::InputText {
                        text: "[document omitted]".into(),
                    },
                    T::InputFile {
                        file_data,
                        filename,
                    } => F::InputFile {
                        file_data: file_data.into_boxed_str(),
                        filename: filename.map(String::into_boxed_str),
                    },
                    T::EncryptedContent { encrypted_content } => F::EncryptedContent {
                        encrypted_content: encrypted_content.into_boxed_str(),
                    },
                })
                .collect(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::Model;

    #[test]
    fn developer_context_uses_live_thinking_instead_of_stale_config() {
        let mut config = ModelConfig::for_sim(Model::Sol62);
        config.thinking = Thinking::Max;
        let json = |item: &ResponseItem| serde_json::to_string(item).expect("serializes");
        assert!(
            json(&developer_context(&config, Thinking::Ultra, true))
                .contains("Proactive multi-agent delegation is active.")
        );
        assert!(
            json(&developer_context_for_sim(&config, true))
                .contains("Do not spawn sub-agents unless the user")
        );
        config.thinking = Thinking::Ultra;
        assert!(
            json(&developer_context(&config, Thinking::High, true))
                .contains("Do not spawn sub-agents unless the user")
        );
    }
}
