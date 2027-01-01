use crate::sim::{Mutation, mutated};
use std::sync::Arc;

use nanocode_backend_antigravity_client::Content;
use serde_json::{Map, Value};

pub(crate) const CLEARED: &str = "[Old tool result content cleared]";
const MIN_CLEARABLE_CHARS: u64 = 64;

fn estimate_text_tokens(text: &str) -> u64 {
    let units = if text.is_ascii() {
        text.len()
    } else {
        text.encode_utf16().count()
    };
    (units as u64).div_ceil(4)
}

fn is_clearable_text(text: &str) -> bool {
    text.chars().count() as u64 >= MIN_CLEARABLE_CHARS
}

fn response_tokens(value: &Value) -> u64 {
    match value {
        Value::String(text) if is_clearable_text(text) => estimate_text_tokens(text),
        Value::Object(map) => map
            .values()
            .filter_map(Value::as_str)
            .filter(|text| is_clearable_text(text))
            .map(estimate_text_tokens)
            .fold(0_u64, u64::saturating_add),
        _ => 0,
    }
}

fn clear_value(value: &Value) -> Value {
    match value {
        Value::String(text) if is_clearable_text(text) => Value::String(CLEARED.to_owned()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, field)| {
                    let replacement = match field {
                        Value::String(text) if is_clearable_text(text) => {
                            Value::String(CLEARED.to_owned())
                        }
                        other => other.clone(),
                    };
                    (key.clone(), replacement)
                })
                .collect::<Map<_, _>>(),
        ),
        other => other.clone(),
    }
}

fn cleared_through(tokens: &[u64], keep: u32, at_least_tokens: u64) -> usize {
    let keep = usize::try_from(keep).unwrap_or(usize::MAX);
    let Some(limit) = tokens.len().checked_sub(keep) else {
        return 0;
    };
    let mut cleared = 0;
    let mut pending = 0_u64;
    for (index, &count) in tokens.iter().take(limit).enumerate() {
        pending = pending.saturating_add(count);
        if pending >= at_least_tokens {
            cleared = index + 1;
            pending = 0;
        }
    }
    cleared
}

fn clearable_positions(contents: &[Content]) -> (Vec<(usize, usize)>, Vec<u64>) {
    let mut entries = Vec::new();
    let mut tokens = Vec::new();
    let diverge = mutated(Mutation::ClearingMediaEstimateDiverges);
    for (content_index, content) in contents.iter().enumerate() {
        for (part_index, part) in content.parts.iter().enumerate() {
            let Some(response) = part.function_response.as_ref() else {
                continue;
            };
            let media_tokens = response
                .parts
                .iter()
                .filter_map(|part| part.inline_data.as_ref())
                .map(|blob| {
                    if !diverge
                        || blob.mime_type.starts_with("image/")
                        || nanocode_durability::BlobUrl::is_blob_url(&blob.data)
                    {
                        1024
                    } else {
                        (blob.data.len() as u64) / 4 + 256
                    }
                })
                .fold(0_u64, u64::saturating_add);
            let total = response_tokens(&response.response).saturating_add(media_tokens);
            if total > 0 {
                entries.push((content_index, part_index));
                tokens.push(total);
            }
        }
    }
    (entries, tokens)
}

fn apply_clearing(contents: &[Content], entries: &[(usize, usize)]) -> Arc<Vec<Content>> {
    let mut out = contents.to_vec();
    for &(content_index, part_index) in entries {
        if let Some(content) = out.get_mut(content_index)
            && let Some(part) = content.parts_mut().get_mut(part_index)
            && let Some(response) = part.function_response.as_mut()
        {
            response.response = clear_value(&response.response);
            response.parts.clear();
        }
    }
    Arc::new(out)
}

pub(crate) fn clear_contents(
    contents: &Arc<Vec<Content>>,
    policy: Option<(u32, u64)>,
) -> Arc<Vec<Content>> {
    if mutated(Mutation::ClearingSkipped) {
        return Arc::clone(contents);
    }
    let Some((keep, at_least_tokens)) = policy.filter(|&(_, min)| min > 0) else {
        return Arc::clone(contents);
    };
    let (entries, tokens) = clearable_positions(contents);
    let cleared = cleared_through(&tokens, keep, at_least_tokens);
    match entries.get(..cleared).filter(|slice| !slice.is_empty()) {
        Some(slice) => apply_clearing(contents, slice),
        None => Arc::clone(contents),
    }
}

pub(crate) fn clear_all_responses(contents: &Arc<Vec<Content>>) -> Option<Arc<Vec<Content>>> {
    let (entries, _) = clearable_positions(contents);
    (!entries.is_empty()).then(|| apply_clearing(contents, &entries))
}

fn has_function_response(content: &Content) -> bool {
    content
        .parts
        .iter()
        .any(|part| part.function_response.is_some())
}

fn is_plain_user(content: &Content) -> bool {
    content.role == "user" && !has_function_response(content)
}

fn drop_oldest_half(contents: &[Content]) -> Option<Vec<Content>> {
    let len = contents.len();
    if len <= 1 {
        return None;
    }
    let half = len / 2;
    if let Some(cut) = (half..len)
        .chain(1..half)
        .find(|&index| contents.get(index).is_some_and(is_plain_user))
    {
        return Some(contents[cut..].to_vec());
    }
    if let Some(first) = contents.first().filter(|first| is_plain_user(first))
        && let Some(cut) = (half.max(2)..len)
            .chain(2..half.max(2))
            .find(|&index| contents.get(index).is_some_and(|item| item.role == "model"))
    {
        let tail = &contents[cut..];
        let mut out = Vec::with_capacity(tail.len() + 1);
        out.push(first.clone());
        out.extend_from_slice(tail);
        return Some(out);
    }
    (len > 2
        && contents
            .get(2)
            .is_some_and(|item| !has_function_response(item)))
    .then(|| contents[2..].to_vec())
}

fn visit_value_strings<'a>(value: &'a Value, mut f: impl FnMut(&'a str)) {
    let mut stack = vec![value];
    while let Some(node) = stack.pop() {
        match node {
            Value::String(text) => f(text),
            Value::Array(items) => stack.extend(items.iter()),
            Value::Object(map) => stack.extend(map.values()),
            _ => {}
        }
    }
}

fn truncate_in_half(text: &mut String, cutoff: usize) {
    if text.len() < cutoff {
        return;
    }
    let mut cut = text.len() / 2;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text.truncate(cut);
}

fn halve_value_strings(value: &mut Value, cutoff: usize) {
    let mut stack = vec![value];
    while let Some(node) = stack.pop() {
        match node {
            Value::String(text) => truncate_in_half(text, cutoff),
            Value::Array(items) => stack.extend(items.iter_mut()),
            Value::Object(map) => stack.extend(map.values_mut()),
            _ => {}
        }
    }
}

fn halve_longest_strings(contents: &[Content]) -> Option<Vec<Content>> {
    let floor = usize::try_from(MIN_CLEARABLE_CHARS).unwrap_or(64);
    let mut before = 0_usize;
    for content in contents {
        for part in content.parts.iter() {
            if let Some(text) = part.text.as_deref() {
                before = before.max(text.len());
            }
            if let Some(call) = part.function_call.as_ref() {
                visit_value_strings(&call.args, |text| before = before.max(text.len()));
            }
            if let Some(response) = part.function_response.as_ref() {
                visit_value_strings(&response.response, |text| before = before.max(text.len()));
            }
        }
    }
    if before <= floor {
        return None;
    }
    let cutoff = (before / 2).max(floor);
    let mut out = contents.to_vec();
    for content in &mut out {
        for part in content.parts_mut() {
            if let Some(text) = part.text.as_mut() {
                truncate_in_half(text, cutoff);
            }
            if let Some(call) = part.function_call.as_mut() {
                halve_value_strings(&mut call.args, cutoff);
            }
            if let Some(response) = part.function_response.as_mut() {
                halve_value_strings(&mut response.response, cutoff);
            }
        }
    }
    Some(out)
}

pub(crate) fn shrink_for_compaction(contents: &Arc<Vec<Content>>) -> Option<Arc<Vec<Content>>> {
    drop_oldest_half(contents)
        .or_else(|| halve_longest_strings(contents))
        .map(Arc::new)
}
