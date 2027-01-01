use crate::ToolOutputContent;

const APPROX_BYTES_PER_TOKEN: usize = 3;

pub(super) fn truncate_content(
    content: Vec<ToolOutputContent>,
    max_output_tokens: Option<usize>,
) -> (Vec<ToolOutputContent>, bool) {
    let Some(budget) = max_output_tokens.filter(|b| *b != usize::MAX) else {
        return (content, false);
    };
    if content
        .iter()
        .all(|item| matches!(item, ToolOutputContent::InputText { .. }))
    {
        return truncate_text_only(content, budget);
    }
    truncate_mixed(content, budget)
}

fn truncate_text_only(
    content: Vec<ToolOutputContent>,
    max_output_tokens: usize,
) -> (Vec<ToolOutputContent>, bool) {
    let text = content
        .iter()
        .filter_map(|item| match item {
            ToolOutputContent::InputText { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    if text.len() <= max_output_tokens.saturating_mul(APPROX_BYTES_PER_TOKEN) {
        return (content, false);
    }
    let original_token_count = approx_tokens(text.len());
    let total_lines = text.lines().count();
    let truncated = truncate_middle_tokens(&text, max_output_tokens);
    (
        vec![ToolOutputContent::InputText {
            text: format!(
                "Warning: truncated output (original token count: {original_token_count})\nTotal output lines: {total_lines}\n\n{truncated}"
            ),
        }],
        true,
    )
}

fn truncate_mixed(
    content: Vec<ToolOutputContent>,
    max_output_tokens: usize,
) -> (Vec<ToolOutputContent>, bool) {
    let mut output = Vec::with_capacity(content.len());
    let mut remaining = max_output_tokens;
    let mut omitted_text = 0_usize;
    let mut omitted_audio = 0_usize;
    let mut truncated = false;
    for item in content {
        match item {
            ToolOutputContent::InputText { text } if text.is_empty() => {}
            ToolOutputContent::InputText { .. } if remaining == 0 => {
                omitted_text = omitted_text.saturating_add(1);
            }
            ToolOutputContent::InputText { text } => {
                let cost = approx_tokens(text.len());
                if cost <= remaining {
                    output.push(ToolOutputContent::InputText { text });
                    remaining -= cost;
                } else {
                    truncated = true;
                    let snippet = truncate_middle_tokens(&text, remaining);
                    if snippet.is_empty() {
                        omitted_text = omitted_text.saturating_add(1);
                    } else {
                        output.push(ToolOutputContent::InputText { text: snippet });
                    }
                    remaining = 0;
                }
            }
            ToolOutputContent::InputAudio { audio_url } => {
                let cost = nanocode_audio::estimate_audio_token_count(&audio_url);
                if cost <= remaining {
                    output.push(ToolOutputContent::InputAudio { audio_url });
                    remaining -= cost;
                } else {
                    omitted_audio = omitted_audio.saturating_add(1);
                }
            }
            other => output.push(other),
        }
    }
    for (count, kind) in [(omitted_text, "text"), (omitted_audio, "audio")] {
        if count > 0 {
            output.push(ToolOutputContent::InputText {
                text: format!("[omitted {count} {kind} items ...]"),
            });
        }
    }
    (output, truncated || omitted_text > 0 || omitted_audio > 0)
}

fn truncate_middle_tokens(text: &str, max_tokens: usize) -> String {
    if text.is_empty() {
        return String::new();
    }
    let byte_budget = max_tokens.saturating_mul(APPROX_BYTES_PER_TOKEN);
    if byte_budget == 0 {
        return format!("…{} tokens truncated…", approx_tokens(text.len()));
    }
    if text.len() <= byte_budget {
        return text.to_owned();
    }
    let left = byte_budget / 2;
    let right = byte_budget - left;
    let prefix_end = text.floor_char_boundary(left);
    let suffix_start = text
        .ceil_char_boundary(text.len().saturating_sub(right))
        .max(prefix_end);
    format!(
        "{}…{} tokens truncated…{}",
        &text[..prefix_end],
        approx_tokens(text.len() - byte_budget),
        &text[suffix_start..]
    )
}

const fn approx_tokens(bytes: usize) -> usize {
    bytes.saturating_add(APPROX_BYTES_PER_TOKEN - 1) / APPROX_BYTES_PER_TOKEN
}
