use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

pub fn resolve_workspace_path(root: &Path, input: &str) -> PathBuf {
    let raw = Path::new(input);
    let base = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        root.join(raw)
    };
    normalize_lexical(&base)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(Component::ParentDir);
                }
            }
            other => out.push(other),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

pub fn is_within_root(root: &Path, path: &Path) -> bool {
    let nr = normalize_lexical(root);
    let np = normalize_lexical(path);
    np.starts_with(&nr)
}

pub fn strip_workspace_prefix(root: &Path, path: &Path) -> String {
    let nr = normalize_lexical(root);
    let np = normalize_lexical(path);
    np.strip_prefix(&nr)
        .map(|rel| rel.to_string_lossy().into_owned())
        .unwrap_or_else(|_| np.to_string_lossy().into_owned())
}

pub fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut i = max_bytes;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

pub fn ceil_char_boundary(s: &str, min_bytes: usize) -> usize {
    if min_bytes >= s.len() {
        return s.len();
    }
    let mut i = min_bytes;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Truncated {
    pub text: String,
    pub truncated: bool,
    pub original_lines: usize,
    pub original_bytes: usize,
    pub kept_lines: usize,
    pub kept_bytes: usize,
}

pub fn truncate_head(text: &str, max_lines: usize, max_bytes: usize) -> Truncated {
    let original_bytes = text.len();
    let lines: Vec<&str> = text.split('\n').collect();
    let original_lines = lines.len();
    if original_lines <= max_lines && original_bytes <= max_bytes {
        return Truncated {
            text: text.to_owned(),
            truncated: false,
            original_lines,
            original_bytes,
            kept_lines: original_lines,
            kept_bytes: original_bytes,
        };
    }
    let mut kept = Vec::new();
    let mut bytes = 0usize;
    for line in &lines {
        if kept.len() >= max_lines {
            break;
        }
        let added = line.len() + if kept.is_empty() { 0 } else { 1 };
        if bytes + added > max_bytes {
            break;
        }
        kept.push(*line);
        bytes += added;
    }
    let result = kept.join("\n");
    Truncated {
        kept_bytes: result.len(),
        kept_lines: kept.len(),
        text: result,
        truncated: true,
        original_lines,
        original_bytes,
    }
}

pub fn truncate_tail(text: &str, max_lines: usize, max_bytes: usize) -> Truncated {
    let original_bytes = text.len();
    let lines: Vec<&str> = text.split('\n').collect();
    let original_lines = lines.len();
    if original_lines <= max_lines && original_bytes <= max_bytes {
        return Truncated {
            text: text.to_owned(),
            truncated: false,
            original_lines,
            original_bytes,
            kept_lines: original_lines,
            kept_bytes: original_bytes,
        };
    }
    let mut kept: Vec<&str> = Vec::new();
    let mut bytes = 0usize;
    for line in lines.iter().rev() {
        if kept.len() >= max_lines {
            break;
        }
        let added = line.len() + if kept.is_empty() { 0 } else { 1 };
        if bytes + added > max_bytes {
            break;
        }
        kept.push(line);
        bytes += added;
    }
    kept.reverse();
    let result = kept.join("\n");
    Truncated {
        kept_bytes: result.len(),
        kept_lines: kept.len(),
        text: result,
        truncated: true,
        original_lines,
        original_bytes,
    }
}

pub fn truncate_middle(text: &str, max_bytes: usize, marker: &str) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let marker_len = marker.len();
    if max_bytes <= marker_len {
        return marker.to_owned();
    }
    let usable = max_bytes - marker_len;
    let head_len = usable / 2;
    let tail_len = usable - head_len;
    let head_end = floor_char_boundary(text, head_len);
    let tail_start = ceil_char_boundary(text, text.len() - tail_len);
    let mut out = String::with_capacity(max_bytes);
    out.push_str(&text[..head_end]);
    out.push_str(marker);
    out.push_str(&text[tail_start..]);
    out
}

pub fn is_likely_binary(bytes: &[u8]) -> bool {
    let check_len = bytes.len().min(8192);
    let sample = &bytes[..check_len];
    if sample.contains(&0) {
        return true;
    }
    if sample.starts_with(b"%PDF-") {
        return true;
    }
    if sample.starts_with(b"\x89PNG\r\n\x1a\n")
        || sample.starts_with(&[0xFF, 0xD8, 0xFF])
        || sample.starts_with(b"GIF87a")
        || sample.starts_with(b"GIF89a")
        || sample.starts_with(b"PK")
        || sample.starts_with(b"BM")
    {
        return true;
    }
    std::str::from_utf8(sample).is_err()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadWindow {
    pub text: String,
    pub total_lines: usize,
    pub start_line: usize,
    pub end_line: usize,
    pub truncated_bytes: bool,
}

pub fn read_numbered_lines(
    content: &str,
    offset_1based: usize,
    limit: usize,
    max_bytes: usize,
    max_line_chars: Option<usize>,
) -> ReadWindow {
    let lines: Vec<&str> = content.split('\n').collect();
    let total_lines = lines.len();
    let start = if offset_1based == 0 {
        0
    } else {
        offset_1based.saturating_sub(1)
    };
    let end = (start + limit).min(total_lines);
    let width = if end == 0 {
        1
    } else {
        end.ilog10() as usize + 1
    };
    let mut out = String::new();
    let mut bytes_used = 0usize;
    let mut truncated_bytes = false;
    let mut actual_end = start;
    for i in start..end {
        let line = lines[i];
        let display_line = match max_line_chars {
            Some(max) if line.len() > max => {
                let boundary = floor_char_boundary(line, max);
                &line[..boundary]
            }
            _ => line,
        };
        let line_num = i + 1;
        let formatted = format!("{line_num:>width$}\t{display_line}\n");
        if bytes_used + formatted.len() > max_bytes && actual_end > start {
            truncated_bytes = true;
            break;
        }
        out.push_str(&formatted);
        bytes_used += formatted.len();
        actual_end = i + 1;
    }
    ReadWindow {
        text: out,
        total_lines,
        start_line: start + 1,
        end_line: actual_end,
        truncated_bytes,
    }
}

pub fn write_file_creating_parents(path: &Path, content: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, content)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditError {
    NotFound,
    Ambiguous(usize),
    Identical,
}

impl std::fmt::Display for EditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => f.write_str("old text not found in content"),
            Self::Ambiguous(n) => write!(f, "old text matches {n} locations; expected exactly one"),
            Self::Identical => f.write_str("replacement produces identical content"),
        }
    }
}

impl std::error::Error for EditError {}

fn normalize_line_endings(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

pub fn apply_text_edit(
    content: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> Result<(String, usize), EditError> {
    let norm_content = normalize_line_endings(content);
    let norm_old = normalize_line_endings(old);
    if norm_old.is_empty() {
        return Err(EditError::NotFound);
    }
    let positions: Vec<usize> = norm_content
        .match_indices(&norm_old)
        .map(|(i, _)| i)
        .collect();
    if positions.is_empty() {
        return Err(EditError::NotFound);
    }
    if !replace_all && positions.len() > 1 {
        return Err(EditError::Ambiguous(positions.len()));
    }
    let uses_crlf =
        matches!((content.find("\r\n"), content.find('\n')), (Some(c), Some(l)) if c <= l);
    let norm_new = normalize_line_endings(new);
    let replacement = if uses_crlf {
        norm_new.replace('\n', "\r\n")
    } else {
        norm_new
    };
    let mut result = String::with_capacity(norm_content.len());
    let mut last = 0;
    let mut count = 0usize;
    for &pos in &positions {
        if !replace_all && count >= 1 {
            break;
        }
        result.push_str(&norm_content[last..pos]);
        result.push_str(&replacement);
        last = pos + norm_old.len();
        count += 1;
    }
    result.push_str(&norm_content[last..]);
    if result == norm_content {
        return Err(EditError::Identical);
    }
    Ok((result, count))
}

pub fn unified_diff_snippet(
    old: &str,
    new: &str,
    context_lines: usize,
    max_lines: usize,
) -> String {
    let old_lines: Vec<&str> = old.split('\n').collect();
    let new_lines: Vec<&str> = new.split('\n').collect();
    let old_len = old_lines.len();
    let new_len = new_lines.len();
    let max_i = old_len.max(new_len);
    let mut diffs: Vec<(usize, bool, bool)> = Vec::new();
    for i in 0..max_i {
        let o = old_lines.get(i);
        let n = new_lines.get(i);
        if o != n {
            diffs.push((i, o.is_some(), n.is_some()));
        }
    }
    if diffs.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    let mut lines_emitted = 0usize;
    let mut i = 0;
    while i < diffs.len() && lines_emitted < max_lines {
        let start = diffs[i].0.saturating_sub(context_lines);
        let mut end_diff = i;
        while end_diff + 1 < diffs.len() {
            let gap = diffs[end_diff + 1].0 - diffs[end_diff].0;
            if gap <= context_lines * 2 + 1 {
                end_diff += 1;
            } else {
                break;
            }
        }
        let end_line = (diffs[end_diff].0 + context_lines + 1).min(max_i);
        let _ = writeln!(
            out,
            "@@ -{},{} +{},{} @@",
            start + 1,
            end_line - start,
            start + 1,
            end_line - start
        );
        lines_emitted += 1;
        for line_idx in start..end_line {
            if lines_emitted >= max_lines {
                break;
            }
            let old_val = old_lines.get(line_idx);
            let new_val = new_lines.get(line_idx);
            if old_val == new_val {
                if let Some(l) = old_val {
                    let _ = writeln!(out, " {l}");
                    lines_emitted += 1;
                }
            } else {
                if let Some(l) = old_val {
                    let _ = writeln!(out, "-{l}");
                    lines_emitted += 1;
                }
                if lines_emitted < max_lines {
                    if let Some(l) = new_val {
                        let _ = writeln!(out, "+{l}");
                        lines_emitted += 1;
                    }
                }
            }
        }
        i = end_diff + 1;
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntryInfo {
    pub name: String,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
}

pub fn list_dir_sorted(
    path: &Path,
    max_entries: usize,
) -> std::io::Result<(Vec<DirEntryInfo>, bool)> {
    let mut entries = Vec::new();
    let mut overflow = false;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        if entries.len() >= max_entries {
            overflow = true;
            break;
        }
        let metadata = entry.metadata()?;
        let file_type = entry.file_type()?;
        entries.push(DirEntryInfo {
            name: entry.file_name().to_string_lossy().into_owned(),
            is_dir: metadata.is_dir(),
            is_symlink: file_type.is_symlink(),
            size: metadata.len(),
        });
    }
    entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
    Ok((entries, overflow))
}
