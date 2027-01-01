use std::borrow::Cow;

pub const DEFAULT_MAX_LINES: usize = 2000;
pub const DEFAULT_MAX_BYTES: usize = 50 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TruncatedBy {
    Lines,
    Bytes,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TruncationResult {
    pub content: String,
    pub truncated: bool,
    pub truncated_by: Option<TruncatedBy>,
    pub total_lines: usize,
    pub total_bytes: usize,
    pub output_lines: usize,
    pub output_bytes: usize,
    pub last_line_partial: bool,
    pub first_line_exceeds_limit: bool,
    pub max_lines: usize,
    pub max_bytes: usize,
}

pub fn format_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn truncate(
    content: &str,
    max_lines: usize,
    max_bytes: usize,
    from_tail: bool,
) -> TruncationResult {
    let total_bytes = content.len();
    let lines: Vec<&str> = content.split('\n').collect();
    let total_lines = lines.len();
    let mut res = TruncationResult {
        content: String::new(),
        truncated: false,
        truncated_by: None,
        total_lines,
        total_bytes,
        output_lines: total_lines,
        output_bytes: total_bytes,
        last_line_partial: false,
        first_line_exceeds_limit: false,
        max_lines,
        max_bytes,
    };
    if total_lines <= max_lines && total_bytes <= max_bytes {
        res.content = content.to_owned();
        return res;
    }
    res.truncated = true;
    if !from_tail && lines.first().map_or(0, |l| l.len()) > max_bytes {
        res.truncated_by = Some(TruncatedBy::Bytes);
        res.output_lines = 0;
        res.output_bytes = 0;
        res.first_line_exceeds_limit = true;
        return res;
    }
    let (mut out, mut bytes, mut by): (Vec<Cow<'_, str>>, usize, TruncatedBy) =
        (Vec::new(), 0, TruncatedBy::Lines);
    let iter: Box<dyn Iterator<Item = &str>> = if from_tail {
        Box::new(lines.into_iter().rev())
    } else {
        Box::new(lines.into_iter())
    };
    for line in iter {
        if out.len() >= max_lines {
            by = TruncatedBy::Lines;
            break;
        }
        let line_bytes = line.len() + usize::from(!out.is_empty());
        if bytes + line_bytes > max_bytes {
            by = TruncatedBy::Bytes;
            if from_tail && out.is_empty() {
                out.push(Cow::Owned(truncate_string_to_bytes_from_end(
                    line, max_bytes,
                )));
                res.last_line_partial = true;
            }
            break;
        }
        out.push(Cow::Borrowed(line));
        bytes += line_bytes;
    }
    if from_tail {
        out.reverse();
    }
    res.output_lines = out.len();
    res.content = out.join("\n");
    res.output_bytes = res.content.len();
    res.truncated_by = Some(by);
    res
}

pub fn truncate_head(content: &str, max_lines: usize, max_bytes: usize) -> TruncationResult {
    truncate(content, max_lines, max_bytes, false)
}

pub fn truncate_tail(content: &str, max_lines: usize, max_bytes: usize) -> TruncationResult {
    truncate(content, max_lines, max_bytes, true)
}

pub fn truncate_string_to_bytes_from_end(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    text[text.ceil_char_boundary(text.len() - max_bytes)..].to_owned()
}
