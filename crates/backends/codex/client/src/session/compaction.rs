use std::{
    borrow::Borrow,
    collections::{BTreeSet, HashMap, VecDeque},
    sync::LazyLock,
};

use nanocode_digest::Sha256;
use nanocode_sync::Swap;

use crate::client::{
    ContentItem, FunctionOutputBody, FunctionOutputContent, ImageDetail, MessageRole, ResponseItem,
    responses::{AgentMessageContent, ResponseHistory},
};

use super::context::is_contextual_user_message;

const RETAINED_MESSAGE_TOKEN_BUDGET: usize = 64_000;
const COMPACT_USER_MESSAGE_MAX_TOKENS: usize = 20_000;
const MAX_RETAINED_AGENT_MESSAGE_TOKENS: u64 = 10_000;
const APPROX_BYTES_PER_TOKEN: usize = 4;
const RESIZED_IMAGE_BYTES_ESTIMATE: usize = 7_373;
const ORIGINAL_IMAGE_PATCH_SIZE: u32 = 32;
const ORIGINAL_IMAGE_MAX_PATCHES: usize = 10_000;
const MEDIA_ESTIMATE_CACHE_SIZE: usize = 32;
const PDF_PAGE_BYTES_ESTIMATE: usize =
    RESIZED_IMAGE_BYTES_ESTIMATE + nanocode_image::PDF_PAGE_TEXT_TOKENS * APPROX_BYTES_PER_TOKEN;

pub const CONTEXT_WINDOW_TRUNCATED_OUTPUT_MESSAGE: &str =
    "Output exceeded the available model context and was truncated";
pub const SUMMARIZATION_PROMPT: &str = concat!(
    "You are performing a CONTEXT CHECKPOINT COMPACTION. Create a structured handoff summary ",
    "for another LLM that will resume the task.\n\n",
    "Use this EXACT format:\n\n",
    "## Goal\n",
    "[What the task is trying to accomplish, including all explicit deliverables.]\n\n",
    "## Constraints & Preferences\n",
    "- [Any constraints, preferences, or requirements]\n",
    "- [Or \"(none)\" if none]\n\n",
    "## Progress\n",
    "### Done\n",
    "- [x] [Completed tasks/changes]\n\n",
    "### In Progress\n",
    "- [ ] [Current work]\n\n",
    "### Blocked\n",
    "- [Issues preventing progress, if any]\n\n",
    "## Key Decisions\n",
    "- **[Decision]**: [Brief rationale]\n\n",
    "## Next Steps\n",
    "1. [Ordered list of what should happen next]\n\n",
    "## Critical Context\n",
    "- [Exact file paths, commands run, failing test names, and verbatim error messages]\n",
    "- [Or \"(none)\" if none]\n\n",
    "Keep each section concise and factual. Preserve exact file paths, commands run, ",
    "failing test names, function names, and verbatim error messages.\n",
);
pub const SUMMARY_PREFIX: &str = "Another language model started to solve this problem and produced a summary of its thinking process. You also have access to the state of the tools that were used by that language model. Use this to build on the work that has already been done and avoid duplicating work. Here is the summary produced by the other language model, use the information in this summary to assist with your own analysis:";

#[derive(Clone, Default)]
struct MediaEstimateCache {
    entries: HashMap<[u8; 32], Option<usize>>,
    order: VecDeque<[u8; 32]>,
}

static MEDIA_ESTIMATE_CACHE: LazyLock<Swap<MediaEstimateCache>> = LazyLock::new(Swap::default);

#[must_use]
pub fn auto_compact_token_limit(model: &str, context_window_tokens: u64) -> Option<u64> {
    remote_compaction(model).then(|| context_window_compact_token_limit(context_window_tokens))
}

#[must_use]
pub fn remote_compaction(model: &str) -> bool {
    matches!(
        model,
        "gpt-6.3-astra"
            | "gpt-6.2-astra"
            | "gpt-6.2-sol"
            | "gpt-6-astra"
            | "gpt-6.1-sol"
            | "gpt-6-sol"
            | "gpt-6.1-terra"
            | "gpt-6-luna"
            | "gpt-daybreak-blue-latest"
            | "gpt-daybreak-red-latest"
    )
}

#[must_use]
pub const fn context_window_compact_token_limit(context_window_tokens: u64) -> u64 {
    context_window_tokens.saturating_mul(9) / 10
}

#[must_use]
pub fn default_auto_compact_token_limit(_model: &str, context_window_tokens: u64) -> u64 {
    context_window_compact_token_limit(context_window_tokens)
}

#[must_use]
pub const fn trigger() -> ResponseItem {
    ResponseItem::compaction_trigger()
}

#[must_use]
pub fn local_trigger() -> ResponseItem {
    user_text(SUMMARIZATION_PROMPT.into())
}

#[must_use]
pub fn trigger_for(model: &str) -> ResponseItem {
    if remote_compaction(model) {
        trigger()
    } else {
        local_trigger()
    }
}

#[must_use]
pub fn summary_message(summary: &str) -> ResponseItem {
    let body = if summary.is_empty() {
        "(no summary available)"
    } else {
        summary
    };
    user_text(format!("{SUMMARY_PREFIX}\n{body}"))
}

#[must_use]
pub fn is_summary_message(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { role: MessageRole::User, content, .. }
        if matches!(content.as_slice(), [ContentItem::InputText { text }]
            if text.strip_prefix(SUMMARY_PREFIX).is_some_and(|rest| rest.starts_with('\n'))))
}

pub(crate) fn remove_first_item(items: &mut Vec<ResponseItem>) {
    if items.is_empty() {
        return;
    }
    let mut seen_task = false;
    let mut anchor = 0;
    for item in items.iter() {
        match item {
            ResponseItem::Message {
                role: MessageRole::Developer,
                ..
            } => anchor += 1,
            ResponseItem::Message {
                role: MessageRole::User,
                ..
            } => {
                if is_contextual_user_message(item) {
                    anchor += 1;
                } else if !seen_task {
                    seen_task = true;
                    anchor += 1;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    let removed = items.remove(if anchor < items.len() { anchor } else { 0 });
    if let Some(id) = paired_call_id(&removed) {
        items.retain(|item| paired_call_id(item) != Some(id));
    }
}

fn paired_call_id(item: &ResponseItem) -> Option<&str> {
    match item {
        ResponseItem::FunctionCall { call_id, .. }
        | ResponseItem::FunctionCallOutput { call_id, .. }
        | ResponseItem::CustomToolCall { call_id, .. }
        | ResponseItem::CustomToolCallOutput { call_id, .. } => Some(call_id),
        ResponseItem::ToolSearchCall {
            call_id: Some(id), ..
        }
        | ResponseItem::ToolSearchOutput {
            call_id: Some(id), ..
        }
        | ResponseItem::LocalShellCall {
            call_id: Some(id), ..
        } => Some(id),
        _ => None,
    }
}

fn user_text(text: String) -> ResponseItem {
    ResponseItem::message(
        MessageRole::User,
        [ContentItem::InputText {
            text: text.into_boxed_str(),
        }],
    )
}

pub fn trim_tool_outputs_to_fit_context_window(
    history: &mut ResponseHistory,
    request_prefix: &[ResponseItem],
    context_window_tokens: u64,
) -> usize {
    let usable = u128::from(context_window_tokens.saturating_mul(95) / 100);
    let mut est: u128 = request_prefix
        .iter()
        .chain(history.iter())
        .map(|i| u128::from(estimate_item_tokens(i)))
        .sum();
    let mut rewritten = Vec::new();
    let mut consumed = 0;
    for (item, notice) in history_item_groups(history.iter()).rev() {
        if est <= usable {
            break;
        }
        let Some(out) = rewritten_tool_output(item) else {
            break;
        };
        let before = u128::from(estimate_item_tokens(item))
            + notice.map_or(0, |n| u128::from(estimate_item_tokens(n)));
        est = est
            .saturating_sub(before)
            .saturating_add(u128::from(estimate_item_tokens(&out)));
        consumed += 1 + usize::from(notice.is_some());
        rewritten.push(out);
    }
    let count = rewritten.len();
    if count > 0 {
        rewritten.reverse();
        history.replace_suffix(history.len() - consumed, rewritten);
    }
    count
}

fn history_item_groups<T: Borrow<ResponseItem>>(
    items: impl IntoIterator<Item = T>,
) -> std::vec::IntoIter<(T, Option<T>)> {
    let mut iter = items.into_iter().peekable();
    let mut groups = Vec::new();
    while let Some(src) = iter.next() {
        let notice = iter.next_if(|i| is_image_resize_notice(i.borrow()));
        groups.push((src, notice));
    }
    groups.into_iter()
}

fn is_image_resize_notice(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { role: MessageRole::Developer, content, .. }
        if matches!(content.as_slice(), [ContentItem::InputText { text }]
            if text.trim().starts_with("<image_resize_notice>")
                && text.trim().ends_with("</image_resize_notice>")))
}

fn rewritten_tool_output(item: &ResponseItem) -> Option<ResponseItem> {
    let mut out = match item {
        ResponseItem::FunctionCallOutput { .. }
        | ResponseItem::CustomToolCallOutput { .. }
        | ResponseItem::ToolSearchOutput { .. } => item.clone(),
        _ => return None,
    };
    match &mut out {
        ResponseItem::FunctionCallOutput { output, .. }
        | ResponseItem::CustomToolCallOutput { output, .. } => {
            *output = FunctionOutputBody::Text(CONTEXT_WINDOW_TRUNCATED_OUTPUT_MESSAGE.into());
        }
        ResponseItem::ToolSearchOutput { tools, .. } => tools.clear(),
        _ => unreachable!(),
    }
    Some(out)
}

#[must_use]
pub fn install_history(
    history: &[ResponseItem],
    initial_context: &[ResponseItem],
    compaction: ResponseItem,
) -> Vec<ResponseItem> {
    install_history_with_provenance(history, initial_context, compaction, &BTreeSet::new())
}

#[must_use]
pub fn install_history_with_provenance(
    history: &[ResponseItem],
    initial_context: &[ResponseItem],
    compaction: ResponseItem,
    client_authored: &BTreeSet<String>,
) -> Vec<ResponseItem> {
    let mut retained: Vec<ResponseItem> = retained_item_groups(history.iter(), client_authored)
        .filter(|(item, _)| {
            (item.is_user_message()
                && !is_contextual_user_message(item)
                && !is_summary_message(item))
                || is_client_developer_message(item, client_authored)
                || is_retained_agent_message(item)
        })
        .flat_map(|(src, notice)| std::iter::once(src).chain(notice))
        .cloned()
        .collect();
    let local = is_summary_message(&compaction);
    let budget = if local {
        COMPACT_USER_MESSAGE_MAX_TOKENS
    } else {
        RETAINED_MESSAGE_TOKEN_BUDGET
    };
    if local {
        retained = retained
            .into_iter()
            .filter(|item| !is_image_resize_notice(item))
            .map(|mut item| {
                if !is_client_developer_message(&item, client_authored)
                    && let ResponseItem::Message {
                        ref mut content, ..
                    } = item
                {
                    content.retain(|p| matches!(p, ContentItem::InputText { .. }));
                    if content.is_empty() {
                        content.push(ContentItem::InputText {
                            text: Box::from(""),
                        });
                    }
                }
                item
            })
            .collect();
    }
    let mut installed = truncate_retained_messages(retained, budget, client_authored);
    let at = installed
        .iter()
        .rposition(|item| item.is_user_message() || is_retained_agent_message(item))
        .unwrap_or(installed.len());
    installed.splice(at..at, initial_context.iter().cloned());
    installed.push(compaction);
    installed
}

fn is_retained_agent_message(item: &ResponseItem) -> bool {
    let ResponseItem::AgentMessage {
        author,
        recipient,
        content,
        ..
    } = item
    else {
        return false;
    };
    let text = match content.first() {
        Some(AgentMessageContent::InputText { text }) => text.as_ref(),
        _ => "",
    };
    let descendant = author
        .strip_prefix(recipient.as_ref())
        .is_some_and(|s| s.starts_with('/'))
        && (text.starts_with("Message Type: MESSAGE\n")
            || text.starts_with("Message Type: CHANNEL_POST\n"));
    !descendant
        && !text.starts_with("Message Type: FINAL_ANSWER\n")
        && estimate_item_tokens(item) <= MAX_RETAINED_AGENT_MESSAGE_TOKENS
}

fn is_client_developer_message(item: &ResponseItem, client_authored: &BTreeSet<String>) -> bool {
    matches!(
        item,
        ResponseItem::Message {
            role: MessageRole::Developer,
            ..
        }
    ) && item
        .id()
        .is_some_and(|id| client_authored.contains(id.as_str()))
}

fn retained_item_groups<T: Borrow<ResponseItem>>(
    items: impl IntoIterator<Item = T>,
    client_authored: &BTreeSet<String>,
) -> std::vec::IntoIter<(T, Option<T>)> {
    history_item_groups(items)
        .flat_map(|(src, mut notice)| {
            let indep =
                notice.take_if(|i| is_client_developer_message((*i).borrow(), client_authored));
            std::iter::once((src, notice)).chain(indep.map(|i| (i, None)))
        })
        .collect::<Vec<_>>()
        .into_iter()
}

fn truncate_retained_messages(
    items: Vec<ResponseItem>,
    max_tokens: usize,
    client_authored: &BTreeSet<String>,
) -> Vec<ResponseItem> {
    let mut remaining = max_tokens;
    let mut retained = Vec::with_capacity(items.len());
    for (item, notice) in retained_item_groups(items, client_authored).rev() {
        if remaining == 0 {
            continue;
        }
        let notice_tokens = notice
            .as_ref()
            .map_or(0, |i| message_token_count(i, false).max(1));
        let available = remaining.saturating_sub(notice_tokens);
        let dev = is_client_developer_message(&item, client_authored);
        let content_tokens = message_token_count(&item, !dev);
        let tokens = if dev {
            usize::try_from(estimate_item_tokens(&item)).unwrap_or(usize::MAX)
        } else {
            content_tokens.max(1)
        };
        if tokens.saturating_add(notice_tokens) <= remaining {
            if let Some(n) = notice {
                retained.push(n);
            }
            retained.push(item);
            remaining = remaining
                .saturating_sub(tokens)
                .saturating_sub(notice_tokens);
            continue;
        }
        let budget = if dev {
            available.saturating_sub(tokens.saturating_sub(content_tokens))
        } else {
            available
        };
        let has_images = !dev
            && matches!(&item, ResponseItem::Message { content, .. }
                if content.iter().any(is_image_content));
        remaining = 0;
        if available == 0 {
            continue;
        }
        let truncated = if has_images {
            truncate_message_with_images(item, budget)
        } else {
            truncate_message_text(item, budget)
        };
        let Some(mut item) = truncated else {
            continue;
        };
        if dev {
            let est = usize::try_from(estimate_item_tokens(&item)).unwrap_or(usize::MAX);
            if est > available {
                let adj = budget.saturating_sub(est - available).saturating_sub(1);
                let Some(fixed) = truncate_message_text(item, adj) else {
                    continue;
                };
                if usize::try_from(estimate_item_tokens(&fixed)).unwrap_or(usize::MAX) > available {
                    continue;
                }
                item = fixed;
            }
        }
        if let Some(n) = notice {
            retained.push(n);
        }
        retained.push(item);
    }
    retained.reverse();
    retained
}

fn is_image_content(part: &ContentItem) -> bool {
    matches!(
        part,
        ContentItem::InputImage { .. } | ContentItem::InputImageFile { .. }
    )
}

fn content_part_tokens(part: &ContentItem, include_media: bool) -> usize {
    match part {
        ContentItem::InputText { text }
        | ContentItem::OutputText { text, .. }
        | ContentItem::Refusal { refusal: text } => approx_tokens(text.len()),
        ContentItem::InputImage { image_url, detail } if include_media => {
            approx_tokens(image_bytes(image_url, *detail))
        }
        ContentItem::InputImageFile { .. } if include_media => {
            approx_tokens(RESIZED_IMAGE_BYTES_ESTIMATE)
        }
        ContentItem::InputFile { file_data, .. } if include_media => {
            approx_tokens(file_bytes_estimate(file_data))
        }
        _ => 0,
    }
}

fn message_token_count(item: &ResponseItem, include_media: bool) -> usize {
    match item {
        ResponseItem::Message { content, .. } => content
            .iter()
            .map(|p| content_part_tokens(p, include_media))
            .sum(),
        _ => usize::try_from(estimate_item_tokens(item)).unwrap_or(usize::MAX),
    }
}

fn truncate_text_part(text: &mut Box<str>, remaining: &mut usize) -> bool {
    if *remaining == 0 {
        return false;
    }
    let tokens = approx_tokens(text.len());
    if tokens <= *remaining {
        *remaining -= tokens;
    } else {
        *text = truncate_middle_with_token_budget(text, *remaining).into_boxed_str();
        *remaining = 0;
    }
    !text.is_empty()
}

fn retain_file_part(file_data: &str, remaining: &mut usize) -> bool {
    if crate::sim::mutated(crate::sim::Mutation::RetainedFileUncharged) {
        return true;
    }
    let tokens = approx_tokens(file_bytes_estimate(file_data));
    if tokens <= *remaining {
        *remaining -= tokens;
        true
    } else {
        false
    }
}

fn truncate_message_with_images(mut item: ResponseItem, max_tokens: usize) -> Option<ResponseItem> {
    let ResponseItem::Message { content, .. } = &mut item else {
        return None;
    };
    let mut remaining = max_tokens;
    let mut retained = Vec::with_capacity(content.len());
    while let Some(last) = content.len().checked_sub(1) {
        let image_idx = match &content[last] {
            p if is_image_content(p) => Some(last),
            ContentItem::InputText { text }
                if text.as_ref() == "</image>"
                    && last > 0
                    && is_image_content(&content[last - 1]) =>
            {
                Some(last - 1)
            }
            _ => None,
        };
        if let Some(idx) = image_idx {
            let has_open = idx > 0
                && matches!(&content[idx - 1], ContentItem::InputText { text }
                    if text.as_ref() == "<image>"
                        || (text.starts_with("<image name=") && text.ends_with('>')));
            let start = idx - usize::from(has_open);
            let tokens: usize = content[start..]
                .iter()
                .map(|p| content_part_tokens(p, true))
                .sum();
            let fits = tokens <= remaining;
            remaining = if fits { remaining - tokens } else { 0 };
            for part in content.drain(start..).rev() {
                if fits {
                    retained.push(part);
                }
            }
            continue;
        }
        let mut part = content.pop()?;
        let keep = match &mut part {
            ContentItem::InputText { text }
            | ContentItem::OutputText { text, .. }
            | ContentItem::Refusal { refusal: text } => truncate_text_part(text, &mut remaining),
            ContentItem::InputAudio { .. } => true,
            ContentItem::InputFile { file_data, .. } => retain_file_part(file_data, &mut remaining),
            ContentItem::InputImage { .. } | ContentItem::InputImageFile { .. } => unreachable!(),
        };
        if keep {
            retained.push(part);
        }
    }
    if retained.is_empty() {
        return None;
    }
    retained.reverse();
    *content = retained;
    Some(item)
}

fn truncate_message_text(mut item: ResponseItem, max_tokens: usize) -> Option<ResponseItem> {
    let ResponseItem::Message { content, .. } = &mut item else {
        return None;
    };
    let mut remaining = max_tokens;
    let mut out = Vec::with_capacity(content.len());
    for mut part in std::mem::take(content) {
        let keep = match &mut part {
            ContentItem::InputText { text }
            | ContentItem::OutputText { text, .. }
            | ContentItem::Refusal { refusal: text } => truncate_text_part(text, &mut remaining),
            ContentItem::InputImage { .. } | ContentItem::InputImageFile { .. } => true,
            ContentItem::InputFile { file_data, .. } => retain_file_part(file_data, &mut remaining),
            ContentItem::InputAudio { audio_url } => {
                let tokens = approx_tokens(audio_bytes(audio_url));
                if tokens <= remaining {
                    remaining -= tokens;
                    true
                } else {
                    false
                }
            }
        };
        if keep {
            out.push(part);
        }
    }
    if out.is_empty() {
        return None;
    }
    *content = out;
    Some(item)
}

#[must_use]
pub fn truncate_middle_with_token_budget(text: &str, max_tokens: usize) -> String {
    if text.is_empty() {
        return String::new();
    }
    let max_bytes = max_tokens.saturating_mul(APPROX_BYTES_PER_TOKEN);
    if max_tokens > 0 && text.len() <= max_bytes {
        return text.to_owned();
    }
    let widest = format!("…{} tokens truncated…", approx_tokens(text.len()));
    if max_bytes <= widest.len() {
        return widest;
    }
    let kept = max_bytes - widest.len();
    let left = kept.saturating_mul(3) / 10;
    let prefix_end = text.floor_char_boundary(left);
    let suffix_start = text
        .ceil_char_boundary(text.len().saturating_sub(kept - left))
        .max(prefix_end);
    format!(
        "{}…{} tokens truncated…{}",
        &text[..prefix_end],
        approx_tokens(suffix_start - prefix_end),
        &text[suffix_start..]
    )
}

#[must_use]
pub fn estimate_item_tokens(item: &ResponseItem) -> u64 {
    u64::try_from(approx_tokens(model_visible_len(item))).unwrap_or(u64::MAX)
}

fn model_visible_len(item: &ResponseItem) -> usize {
    match item {
        ResponseItem::Message { content, .. } => content
            .iter()
            .map(|p| match p {
                ContentItem::InputText { text }
                | ContentItem::OutputText { text, .. }
                | ContentItem::Refusal { refusal: text } => text.len(),
                ContentItem::InputImage { image_url, detail } => image_bytes(image_url, *detail),
                ContentItem::InputImageFile { detail, .. } => image_file_bytes(*detail),
                ContentItem::InputAudio { audio_url } => audio_bytes(audio_url),
                ContentItem::InputFile { file_data, .. } => file_bytes_estimate(file_data),
            })
            .fold(0, usize::saturating_add),
        ResponseItem::AgentMessage {
            author,
            recipient,
            content,
            ..
        } => content
            .iter()
            .map(|p| match p {
                AgentMessageContent::InputText { text } => text.len(),
                AgentMessageContent::EncryptedContent { encrypted_content } => {
                    encrypted_content.len().saturating_mul(9).div_ceil(16)
                }
            })
            .fold(
                author.len().saturating_add(recipient.len()),
                usize::saturating_add,
            ),
        ResponseItem::Reasoning {
            encrypted_content: Some(c),
            ..
        }
        | ResponseItem::ContextCompaction {
            encrypted_content: Some(c),
            ..
        }
        | ResponseItem::Compaction {
            encrypted_content: c,
            ..
        } => (c.len().saturating_mul(3) / 4).saturating_sub(650),
        ResponseItem::FunctionCall {
            name,
            namespace,
            arguments: input,
            ..
        }
        | ResponseItem::CustomToolCall {
            name,
            namespace,
            input,
            ..
        } => name
            .len()
            .saturating_add(namespace.as_deref().unwrap_or("functions").len())
            .saturating_add(input.len()),
        ResponseItem::FunctionCallOutput {
            call_id, output, ..
        } => output_bytes(output).saturating_add(call_id.len()),
        ResponseItem::CustomToolCallOutput {
            call_id,
            name,
            output,
            ..
        } => output_bytes(output)
            .saturating_add(call_id.len())
            .saturating_add(name.as_deref().unwrap_or_default().len()),
        ResponseItem::AdditionalTools { tools, .. } => json_bytes(tools),
        ResponseItem::ToolSearchCall { arguments, .. } => json_bytes(arguments),
        ResponseItem::ToolSearchOutput { tools, .. } => json_bytes(tools),
        ResponseItem::LocalShellCall { action, .. } => json_bytes(action),
        ResponseItem::WebSearchCall { action, .. } => action.as_ref().map_or(0, json_bytes),
        ResponseItem::ImageGenerationCall {
            revised_prompt,
            result,
            ..
        } => revised_prompt
            .as_deref()
            .unwrap_or_default()
            .len()
            .saturating_add(if result.is_empty() {
                0
            } else {
                RESIZED_IMAGE_BYTES_ESTIMATE
            }),
        _ => 0,
    }
}

fn json_bytes(v: &(impl serde::Serialize + ?Sized)) -> usize {
    serde_json::to_vec(v).map_or(0, |b| b.len())
}

fn output_bytes(output: &FunctionOutputBody) -> usize {
    match output {
        FunctionOutputBody::Text(text) => text.len(),
        FunctionOutputBody::Content(content) => content
            .iter()
            .map(|p| match p {
                FunctionOutputContent::InputText { text } => text.len(),
                FunctionOutputContent::InputImage { image_url, detail } => {
                    image_bytes(image_url, *detail)
                }
                FunctionOutputContent::InputImageFile { detail, .. } => image_file_bytes(*detail),
                FunctionOutputContent::InputAudio { audio_url } => audio_bytes(audio_url),
                FunctionOutputContent::InputFile { file_data, .. } => {
                    file_bytes_estimate(file_data)
                }
                FunctionOutputContent::EncryptedContent { encrypted_content } => {
                    encrypted_content.len().saturating_mul(9).div_ceil(16)
                }
            })
            .fold(0, usize::saturating_add),
    }
}

fn image_bytes(url: &str, detail: Option<ImageDetail>) -> usize {
    if detail == Some(ImageDetail::Original) {
        cached_estimate(url, || {
            let bytes = decode_base64_data_url(url, true, |mime| {
                mime.get(..6)
                    .is_some_and(|p| p.eq_ignore_ascii_case("image/"))
            })?;
            let (w, h) = nanocode_image::dimensions(&bytes)?;
            let patches = usize::try_from(
                u64::from(w.div_ceil(ORIGINAL_IMAGE_PATCH_SIZE))
                    * u64::from(h.div_ceil(ORIGINAL_IMAGE_PATCH_SIZE)),
            )
            .unwrap_or(usize::MAX)
            .min(ORIGINAL_IMAGE_MAX_PATCHES);
            Some(patches.saturating_mul(APPROX_BYTES_PER_TOKEN))
        })
        .unwrap_or(RESIZED_IMAGE_BYTES_ESTIMATE)
    } else {
        RESIZED_IMAGE_BYTES_ESTIMATE
    }
}

fn image_file_bytes(detail: Option<ImageDetail>) -> usize {
    if detail == Some(ImageDetail::Original) {
        ORIGINAL_IMAGE_MAX_PATCHES.saturating_mul(APPROX_BYTES_PER_TOKEN)
    } else {
        RESIZED_IMAGE_BYTES_ESTIMATE
    }
}

fn audio_bytes(url: &str) -> usize {
    nanocode_audio::estimate_audio_token_count(url).saturating_mul(APPROX_BYTES_PER_TOKEN)
}

fn file_bytes_estimate(file_data: &str) -> usize {
    if crate::sim::mutated(crate::sim::Mutation::FileEstimatedByLength) {
        return file_data.len();
    }
    cached_estimate(file_data, || {
        let bytes = decode_base64_data_url(file_data, false, |mime| {
            mime.eq_ignore_ascii_case("application/pdf")
        })?;
        Some(nanocode_image::pdf_pages(&bytes)?.saturating_mul(PDF_PAGE_BYTES_ESTIMATE))
    })
    .unwrap_or(file_data.len())
}

fn decode_base64_data_url(
    url: &str,
    case_insensitive_scheme: bool,
    mime_ok: impl FnOnce(&str) -> bool,
) -> Option<Vec<u8>> {
    let rest = if case_insensitive_scheme {
        url.get(..5)
            .filter(|p| p.eq_ignore_ascii_case("data:"))
            .map(|_| &url[5..])?
    } else {
        url.strip_prefix("data:")?
    };
    let (meta, payload) = rest.split_once(',')?;
    let mut parts = meta.split(';');
    let mime = parts.next().unwrap_or_default();
    if !mime_ok(mime) || !parts.any(|p| p.eq_ignore_ascii_case("base64")) {
        return None;
    }
    nanocode_sys::base64::STANDARD.decode(payload).ok()
}

fn cached_estimate(source: &str, estimate: impl FnOnce() -> Option<usize>) -> Option<usize> {
    let key = Sha256::digest(source.as_bytes());
    let value = match MEDIA_ESTIMATE_CACHE.load().entries.get(&key) {
        Some(v) => *v,
        None => estimate(),
    };
    MEDIA_ESTIMATE_CACHE.rcu(|cache| {
        let mut cache = MediaEstimateCache::clone(cache);
        if cache.entries.contains_key(&key) {
            cache.order.retain(|k| k != &key);
        }
        cache.entries.insert(key, value);
        cache.order.push_back(key);
        while cache.entries.len() > MEDIA_ESTIMATE_CACHE_SIZE {
            let Some(oldest) = cache.order.pop_front() else {
                break;
            };
            cache.entries.remove(&oldest);
        }
        cache
    });
    value
}

const fn approx_tokens(bytes: usize) -> usize {
    bytes.saturating_add(APPROX_BYTES_PER_TOKEN - 1) / APPROX_BYTES_PER_TOKEN
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: MessageRole, text: &str) -> ResponseItem {
        let part = match role {
            MessageRole::Assistant => ContentItem::output_text(text),
            _ => ContentItem::input_text(text),
        };
        ResponseItem::message(role, [part])
    }

    fn json_vec(items: &[ResponseItem]) -> Vec<serde_json::Value> {
        items
            .iter()
            .map(|i| serde_json::to_value(i).unwrap())
            .collect()
    }

    #[test]
    fn remove_first_item_preserves_leading_anchors_and_drops_paired_tool_calls() {
        let dev = msg(MessageRole::Developer, "developer instructions");
        let env = msg(
            MessageRole::User,
            "<environment_context>\ncwd=/tmp\n</environment_context>",
        );
        let task = msg(MessageRole::User, "fix the bug");
        let assistant = msg(MessageRole::Assistant, "investigating");
        let call: ResponseItem = serde_json::from_value(serde_json::json!({
            "type": "function_call", "call_id": "call_1", "name": "exec_command", "arguments": "{}"
        }))
        .unwrap();
        let output = ResponseItem::function_call_output(
            "call_1".into(),
            FunctionOutputBody::Text("ok".into()),
        );
        let followup = msg(MessageRole::User, "next step");
        let done = msg(MessageRole::Assistant, "done");
        let mut h = vec![
            dev.clone(),
            env.clone(),
            task.clone(),
            assistant,
            call,
            output,
            followup.clone(),
            done.clone(),
        ];

        remove_first_item(&mut h);
        assert_eq!(h.len(), 7);
        assert_eq!(
            json_vec(&h[..3]),
            json_vec(&[dev.clone(), env.clone(), task.clone()])
        );
        assert!(matches!(h[3], ResponseItem::FunctionCall { .. }));

        remove_first_item(&mut h);
        assert_eq!(
            json_vec(&h),
            json_vec(&[
                dev.clone(),
                env.clone(),
                task.clone(),
                followup,
                done.clone()
            ])
        );
        remove_first_item(&mut h);
        assert_eq!(
            json_vec(&h),
            json_vec(&[dev.clone(), env.clone(), task.clone(), done])
        );
        remove_first_item(&mut h);
        assert_eq!(json_vec(&h), json_vec(&[dev, env.clone(), task.clone()]));
        remove_first_item(&mut h);
        assert_eq!(json_vec(&h), json_vec(&[env, task]));
    }

    #[test]
    fn remove_first_item_falls_back_to_index_zero_when_only_anchors_remain() {
        let task = msg(MessageRole::User, "only task");
        let mut h = vec![
            msg(MessageRole::Developer, "developer instructions"),
            task.clone(),
        ];
        remove_first_item(&mut h);
        assert_eq!(json_vec(&h), json_vec(&[task]));
        remove_first_item(&mut h);
        assert!(h.is_empty());
    }

    #[test]
    fn refusal_contributes_to_model_visible_len_and_session_output_text() {
        let refusal = ResponseItem::message(
            MessageRole::Assistant,
            [ContentItem::refusal("refused response")],
        );
        assert_eq!(model_visible_len(&refusal), "refused response".len());
        assert_eq!(
            super::super::response::output_text(&[refusal]),
            "refused response"
        );
    }

    #[test]
    fn summarization_prompt_has_structured_handoff_sections() {
        for s in [
            "## Goal",
            "## Constraints & Preferences",
            "## Progress",
            "### Done",
            "### In Progress",
            "### Blocked",
            "## Key Decisions",
            "## Next Steps",
            "## Critical Context",
        ] {
            assert!(SUMMARIZATION_PROMPT.contains(s), "missing section {s}");
        }
    }

    #[test]
    fn truncate_middle_with_token_budget_uses_30_70_tail_bias() {
        let truncated = truncate_middle_with_token_budget(
            &format!("{}{}", "H".repeat(1_000), "T".repeat(1_000)),
            100,
        );
        let a = truncated.find('…').unwrap();
        let b = truncated.rfind('…').unwrap() + '…'.len_utf8();
        assert!(truncated[..a].bytes().all(|x| x == b'H'));
        assert!(truncated[b..].bytes().all(|x| x == b'T'));
        assert!(truncated[b..].len() > truncated[..a].len() * 2);
        assert!(truncated.len() <= 100 * APPROX_BYTES_PER_TOKEN);
    }

    #[test]
    fn default_auto_compact_token_limit_matches_upstream_window() {
        for model in ["claude-opus-5-5", "claude-sonnet-5-5", "claude-fable-5-2"] {
            assert_eq!(default_auto_compact_token_limit(model, 1_000_000), 900_000);
            assert_eq!(default_auto_compact_token_limit(model, 200_000), 180_000);
        }
        assert_eq!(
            default_auto_compact_token_limit("gpt-6.2-sol", 500_000),
            450_000
        );
    }

    #[test]
    fn local_compaction_strips_media_and_uses_empty_summary_fallback() {
        let empty = summary_message("");
        assert!(is_summary_message(&empty));
        let ResponseItem::Message { content, .. } = &empty else {
            panic!()
        };
        assert_eq!(
            serde_json::to_value(content).unwrap(),
            serde_json::to_value([ContentItem::input_text(format!(
                "{SUMMARY_PREFIX}\n(no summary available)"
            ))])
            .unwrap()
        );
        let mut dev = msg(MessageRole::Developer, "pinned developer note");
        dev.set_id(Some("dev_pinned".into()));
        let img = ContentItem::InputImage {
            image_url: "data:image/png;base64,iVBORw0KGgo=".into(),
            detail: None,
        };
        let media_only = ResponseItem::message(MessageRole::User, [img.clone()]);
        let notice = msg(
            MessageRole::Developer,
            "<image_resize_notice>resized</image_resize_notice>",
        );
        let mixed = ResponseItem::message(
            MessageRole::User,
            [
                ContentItem::input_text("inspect this screenshot"),
                img,
                ContentItem::InputAudio {
                    audio_url: "data:audio/wav;base64,AAAA".into(),
                },
            ],
        );
        let ctx = vec![
            msg(MessageRole::Developer, "canonical developer context"),
            msg(
                MessageRole::User,
                "<environment_context>cwd=/repo</environment_context>",
            ),
        ];
        let authored = BTreeSet::from(["dev_pinned".to_owned()]);
        let installed = install_history_with_provenance(
            &[
                dev,
                media_only,
                notice,
                mixed,
                msg(MessageRole::Assistant, "working on it"),
            ],
            &ctx,
            summary_message("handoff notes"),
            &authored,
        );
        assert!(is_summary_message(installed.last().unwrap()));
        for item in &installed {
            if let ResponseItem::Message { content, .. } = item {
                assert!(content.iter().all(|p| !matches!(
                    p,
                    ContentItem::InputImage { .. }
                        | ContentItem::InputImageFile { .. }
                        | ContentItem::InputAudio { .. }
                        | ContentItem::InputFile { .. }
                )));
            }
            assert!(!is_image_resize_notice(item));
        }
        assert_eq!(installed.len(), 6);
        assert_eq!(json_vec(&installed[2..4]), json_vec(&ctx));
        let ResponseItem::Message { content, .. } = &installed[1] else {
            panic!()
        };
        assert_eq!(
            serde_json::to_value(content).unwrap(),
            serde_json::to_value([ContentItem::input_text("")]).unwrap()
        );
    }

    #[test]
    fn remote_compaction_v2_preserves_media_and_stops_on_overflow() {
        let older = msg(MessageRole::User, "older short prompt");
        let filler = msg(
            MessageRole::User,
            &"x".repeat((RETAINED_MESSAGE_TOKEN_BUDGET - 1_500) * APPROX_BYTES_PER_TOKEN),
        );
        let agent: ResponseItem = serde_json::from_value(serde_json::json!({
            "type": "agent_message", "author": "worker", "recipient": "root",
            "content": [{ "type": "text", "text": "a".repeat(2_000 * APPROX_BYTES_PER_TOKEN) }]
        }))
        .unwrap();
        let img_user = ResponseItem::message(
            MessageRole::User,
            [
                ContentItem::input_text("latest visual prompt"),
                ContentItem::InputImage {
                    image_url: "data:image/png;base64,iVBORw0KGgo=".into(),
                    detail: Some(ImageDetail::Low),
                },
            ],
        );
        let ctx = vec![msg(MessageRole::Developer, "canonical context")];
        let compact: ResponseItem = serde_json::from_value(serde_json::json!({
            "type": "compaction", "encrypted_content": "enc_blob_v2"
        }))
        .unwrap();
        let installed = install_history_with_provenance(
            &[older.clone(), agent, filler, img_user],
            &ctx,
            compact.clone(),
            &BTreeSet::new(),
        );
        assert!(
            !installed
                .iter()
                .any(|i| json_vec(&[i.clone()]) == json_vec(&[older.clone()]))
        );
        assert!(installed.iter().any(|i| matches!(i, ResponseItem::Message { content, .. } if content.iter().any(is_image_content))));
        let pos = installed
            .iter()
            .position(|i| json_vec(&[i.clone()]) == json_vec(&ctx))
            .unwrap();
        assert_eq!(pos + 2, installed.len() - 1);
        assert_eq!(
            json_vec(&[installed.last().unwrap().clone()]),
            json_vec(&[compact])
        );
    }
}
