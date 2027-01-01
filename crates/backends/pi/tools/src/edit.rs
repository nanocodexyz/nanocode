use crate::path::resolve_to_cwd;
use nanocode_process_contracts::FileHost;
use serde_json::{Map, Value};
use std::ops::Range;
use std::path::Path;
use std::str::CharIndices;

const INVALID_EDIT: &str =
    "Edit tool input is invalid. Each edit must have string oldText and newText.";
const EMPTY_EDITS: &str =
    "Edit tool input is invalid. edits must contain at least one replacement.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditItem {
    pub old_text: String,
    pub new_text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ResolvedEdit {
    old_text: String,
    new_text: String,
    replace_all: bool,
}

fn normalize_lf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

pub fn normalize_for_fuzzy_match(text: &str) -> String {
    text.split('\n')
        .map(|line| {
            line.trim_end()
                .chars()
                .map(|ch| match ch {
                    '\u{2018}'..='\u{201B}' => '\'',
                    '\u{201C}'..='\u{201F}' => '"',
                    '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
                    '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => {
                        ' '
                    }
                    other => other,
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn original_span(
    source: &mut CharIndices<'_>,
    view: &mut CharIndices<'_>,
    span: Range<usize>,
) -> Option<Range<usize>> {
    let mut start = None;
    while view.offset() < span.end {
        let (index, ch) = view.next()?;
        let (offset, orig) = if ch == '\n' {
            source.find(|(_, c)| matches!(c, '\r' | '\n'))?
        } else {
            source.next()?
        };
        if orig == '\r' && source.as_str().starts_with('\n') {
            source.next()?;
        }
        if index == span.start {
            start = Some(offset);
        }
    }
    Some(start?..source.offset())
}

fn replace_all_opt(map: &Map<String, Value>) -> Option<bool> {
    map.get("replaceAll")
        .or_else(|| map.get("replace_all"))
        .and_then(Value::as_bool)
}

fn parse_edit(val: &Value, default_all: bool) -> Result<ResolvedEdit, String> {
    let map = val.as_object().ok_or_else(|| INVALID_EDIT.to_owned())?;
    let old = map
        .get("oldText")
        .and_then(Value::as_str)
        .ok_or_else(|| INVALID_EDIT.to_owned())?;
    let new = map
        .get("newText")
        .and_then(Value::as_str)
        .ok_or_else(|| INVALID_EDIT.to_owned())?;
    Ok(ResolvedEdit {
        old_text: old.to_owned(),
        new_text: new.to_owned(),
        replace_all: replace_all_opt(map).unwrap_or(default_all),
    })
}

fn prepare_resolved_edits(args: &Value) -> Result<(String, Vec<ResolvedEdit>), String> {
    let map = args
        .as_object()
        .ok_or_else(|| "Edit tool input is invalid. Expected an object.".to_owned())?;
    let path = map
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| "Missing required parameter: path".to_owned())?
        .to_owned();
    let default_all = replace_all_opt(map).unwrap_or(false);

    if let Some(edits_val) = map.get("edits") {
        let resolved = match edits_val {
            Value::String(raw) => serde_json::from_str::<Value>(raw)
                .map_err(|e| format!("Edit tool input is invalid: {e}"))?,
            other => other.clone(),
        };
        let raw_items = match resolved {
            Value::Array(a) => a,
            obj @ Value::Object(_) => vec![obj],
            _ => return Err("Edit tool input is invalid. edits must be an array.".to_owned()),
        };
        let items = raw_items
            .iter()
            .map(|item| parse_edit(item, default_all))
            .collect::<Result<Vec<_>, _>>()?;
        return Ok((path, items));
    }
    if let (Some(old), Some(new)) = (
        map.get("oldText").and_then(Value::as_str),
        map.get("newText").and_then(Value::as_str),
    ) {
        return Ok((
            path,
            vec![ResolvedEdit {
                old_text: old.to_owned(),
                new_text: new.to_owned(),
                replace_all: default_all,
            }],
        ));
    }
    Err(EMPTY_EDITS.to_owned())
}

pub fn prepare_edit_arguments(args: &Value) -> Result<(String, Vec<EditItem>), String> {
    let (path, edits) = prepare_resolved_edits(args)?;
    Ok((
        path,
        edits
            .into_iter()
            .map(|e| EditItem {
                old_text: e.old_text,
                new_text: e.new_text,
            })
            .collect(),
    ))
}

pub fn apply_edits(raw_content: &str, path: &str, edits: &[EditItem]) -> Result<String, String> {
    let resolved: Vec<ResolvedEdit> = edits
        .iter()
        .map(|e| ResolvedEdit {
            old_text: e.old_text.clone(),
            new_text: e.new_text.clone(),
            replace_all: false,
        })
        .collect();
    apply_resolved_edits(raw_content, path, &resolved)
}

fn apply_resolved_edits(raw: &str, path: &str, edits: &[ResolvedEdit]) -> Result<String, String> {
    if edits.is_empty() {
        return Err(EMPTY_EDITS.to_owned());
    }
    let (bom_len, content) = match raw.strip_prefix('\u{FEFF}') {
        Some(rest) => ('\u{FEFF}'.len_utf8(), rest),
        None => (0, raw),
    };
    let crlf = matches!((content.find("\r\n"), content.find('\n')), (Some(c), Some(l)) if c < l);
    let norm = normalize_lf(content);
    let fuzzy = normalize_for_fuzzy_match(&norm);
    let single = edits.len() == 1;
    let mut matched: Vec<(usize, Range<usize>, String)> = Vec::with_capacity(edits.len());

    for (i, edit) in edits.iter().enumerate() {
        let old_lf = normalize_lf(&edit.old_text);
        let new_lf = normalize_lf(&edit.new_text);
        let new_text = if crlf {
            new_lf.replace('\n', "\r\n")
        } else {
            new_lf
        };
        if old_lf.is_empty() {
            let lbl = if single {
                "oldText".into()
            } else {
                format!("edits[{i}].oldText")
            };
            return Err(format!("{lbl} must not be empty in {path}."));
        }

        let fuzzy_old = normalize_for_fuzzy_match(&old_lf);
        let count = if fuzzy_old.is_empty() {
            0
        } else {
            fuzzy.matches(&fuzzy_old).count()
        };
        if !edit.replace_all && count > 1 {
            let (what, noun) = if single {
                ("the text".into(), "The text")
            } else {
                (format!("edits[{i}]"), "Each oldText")
            };
            return Err(format!(
                "Found {count} occurrences of {what} in {path}. {noun} must be unique. Please provide more context to make it unique."
            ));
        }

        let mut view = &norm;
        let mut matches = view.match_indices(&old_lf).peekable();
        if matches.peek().is_none() && !fuzzy_old.is_empty() {
            view = &fuzzy;
            matches = view.match_indices(&fuzzy_old).peekable();
        }
        if matches.peek().is_none() {
            let (what, noun) = if single {
                ("the exact text".into(), "The old text")
            } else {
                (format!("edits[{i}]"), "The oldText")
            };
            return Err(format!(
                "Could not find {what} in {path}. {noun} must match exactly including all whitespace and newlines."
            ));
        }

        let identical = content == view;
        let (mut src, mut chars) = (content.char_indices(), view.char_indices());
        for (start, text) in matches {
            let mut span = start..start + text.len();
            if !identical {
                span = original_span(&mut src, &mut chars, span)
                    .ok_or_else(|| format!("Invalid edit boundary in {path}."))?;
            }
            matched.push((i, span, new_text.clone()));
            if !edit.replace_all {
                break;
            }
        }
    }

    matched.sort_by_key(|e| e.1.start);
    for pair in matched.windows(2) {
        if pair[0].1.end > pair[1].1.start {
            return Err(format!(
                "edits[{}] and edits[{}] overlap in {path}. Merge them into one edit or target disjoint regions.",
                pair[0].0, pair[1].0
            ));
        }
    }

    let mut updated = raw.to_owned();
    for (_, span, new_text) in matched.iter().rev() {
        updated.replace_range(bom_len + span.start..bom_len + span.end, new_text);
    }
    if updated == raw {
        return Err(if single {
            format!(
                "No changes made to {path}. The replacement produced identical content. This might indicate an issue with special characters or the text not existing as expected."
            )
        } else {
            format!("No changes made to {path}. The replacements produced identical content.")
        });
    }
    Ok(updated)
}

pub async fn run(files: &dyn FileHost, cwd: &Path, args: &Value) -> Result<String, String> {
    let (raw_path, edits) = prepare_resolved_edits(args)?;
    let abs = resolve_to_cwd(&raw_path, cwd);
    let raw = files
        .read(&abs)
        .await?
        .ok_or_else(|| format!("File not found: {raw_path}"))?;
    let updated = apply_resolved_edits(&raw, &raw_path, &edits)?;
    files.write(&abs, &updated).await?;
    Ok(format!(
        "Successfully replaced {} block(s) in {raw_path}.",
        edits.len()
    ))
}
