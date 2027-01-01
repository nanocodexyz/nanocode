use serde_json::Value;
use std::{fmt::Write as _, path::Path};

const MAX_READ_BYTES: u64 = 262_144;
const MAX_READ_TOKENS: usize = 25_000;
const BYTES_PER_TOKEN: usize = 4;
const SELECTED_BYTES_PER_TOKEN: u64 = 128;
const ALLOW_LARGE_BYTES_PER_TOKEN: u64 = 3;
const TRUNCATED: &str = "[Truncated: PARTIAL view \u{2014} ";
const USE_OFFSET_LIMIT: &str = "Use offset and limit parameters to read specific portions of the file, or search for specific content instead of reading the whole file.";
const FITS_WITH_ALLOW_LARGE: &str = " To read it anyway, up to what still fits in your context, call Read again with allow_large: true \u{2014} only if you genuinely need all of it or the user asked for the whole file.";
const TOO_LARGE_FOR_ROOM: &str = " Even with allow_large, this is more than fits in the context you have left this turn (other large reads in the same turn share that room).";
const ALLOW_LARGE_UNAVAILABLE: &str =
    " allow_large is not available where this read runs; read it in parts with offset and limit.";
const UNCHANGED: &str = "No changes to make: old_string and new_string are exactly the same.";
const FILE_STATE: &str =
    " (file state is current in your context \u{2014} no need to Read it back)";
const STALE: &str = " (note: the file had been modified on disk since you last read it \u{2014} the edit applied cleanly, but the file contains other changes not in your context. Read it before edits that depend on surrounding content.)";
pub const MAX_PDF_BYTES: u64 = 20 * 1024 * 1024;
pub const MODIFIED_SINCE_READ: &str = "File has been modified since read, either by the user or by a linter. Read it again before attempting to write it.";
pub const NOT_READ: &str = "File has not been read yet. Read it first before writing to it.";

const BINARY_EXTENSIONS: [&str; 87] = [
    ".ico", ".tiff", ".tif", ".mp4", ".mov", ".avi", ".mkv", ".webm", ".wmv", ".flv", ".m4v",
    ".mpeg", ".mpg", ".mp3", ".wav", ".ogg", ".flac", ".aac", ".m4a", ".wma", ".aiff", ".opus",
    ".zip", ".tar", ".gz", ".bz2", ".7z", ".rar", ".xz", ".z", ".tgz", ".iso", ".exe", ".dll",
    ".so", ".dylib", ".bin", ".o", ".a", ".obj", ".lib", ".app", ".msi", ".deb", ".rpm", ".doc",
    ".docx", ".xls", ".xlsx", ".ppt", ".pptx", ".odt", ".ods", ".odp", ".ttf", ".otf", ".woff",
    ".woff2", ".eot", ".pyc", ".pyo", ".class", ".jar", ".war", ".ear", ".node", ".wasm", ".rlib",
    ".sqlite", ".sqlite3", ".db", ".mdb", ".idx", ".psd", ".ai", ".eps", ".sketch", ".fig", ".xd",
    ".blend", ".3ds", ".max", ".swf", ".fla", ".lockb", ".dat", ".data",
];

const READS_FIRST: &str = "claude-fable-5-1:00 claude-fable-5:00 claude-mythos-5-1:00 claude-mythos-5:00 claude-opus-5-5:00 claude-opus-5:00 claude-opus-4-8:00 claude-opus-4-7:00 claude-opus-4-6:01 claude-opus-4-5:01 claude-opus-4-1:01 claude-opus-4:11 claude-sonnet-5-5:00 claude-sonnet-5:00 claude-sonnet-4-6:00 claude-sonnet-4-5:01 claude-sonnet-4:11 claude-haiku-5-5:00 claude-haiku-4-5:01 claude-3-7-sonnet:01 claude-3-5-sonnet:01 claude-3-5-haiku:01";

#[derive(Clone, Copy)]
struct ReadLimits {
    bytes: u64,
    tokens: usize,
}

pub(crate) fn size_text(bytes: u64) -> String {
    let fmt = |v: f64, unit: &str| format!("{}{unit}", format!("{v:.1}").trim_end_matches(".0"));
    let kb = bytes as f64 / 1024.0;
    if kb < 1.0 {
        format!("{bytes} bytes")
    } else if kb < 1024.0 {
        fmt(kb, "KB")
    } else if kb < 1024.0 * 1024.0 {
        fmt(kb / 1024.0, "MB")
    } else {
        fmt(kb / (1024.0 * 1024.0), "GB")
    }
}

pub fn pdf_read(path: &Path, bytes: &[u8]) -> Result<String, String> {
    if bytes.is_empty() {
        return Err(format!("PDF file is empty: {}", path.display()));
    }
    if bytes.len() as u64 > MAX_PDF_BYTES {
        return Err(format!(
            "PDF file exceeds maximum allowed size of {}.",
            size_text(MAX_PDF_BYTES)
        ));
    }
    if !bytes.starts_with(b"%PDF-") {
        return Err(format!(
            "File is not a valid PDF (missing %PDF- header): {}",
            path.display()
        ));
    }
    Ok(format!(
        "PDF file read: {} ({})",
        path.display(),
        size_text(bytes.len() as u64)
    ))
}

pub fn read<I: Iterator<Item = Result<String, String>>>(
    file_path: &str,
    size: u64,
    input: &Value,
    read_token_budget: usize,
    open: impl FnOnce() -> Result<I, String>,
) -> Result<String, String> {
    read_view(file_path, size, input, read_token_budget, open).map(|(text, _)| text)
}

pub fn read_view<I: Iterator<Item = Result<String, String>>>(
    file_path: &str,
    size: u64,
    input: &Value,
    read_token_budget: usize,
    open: impl FnOnce() -> Result<I, String>,
) -> Result<(String, bool), String> {
    let offset = input
        .get("offset")
        .map_or(Some(1), |v| v.as_i64().map(|n| n.max(0).unsigned_abs()))
        .ok_or("invalid offset")?;
    let limit = input
        .get("limit")
        .map(|v| v.as_u64().ok_or("invalid limit"))
        .transpose()?
        .filter(|&n| n > 0);
    let opted = input
        .get("allow_large")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let defaults = ReadLimits {
        bytes: MAX_READ_BYTES,
        tokens: MAX_READ_TOKENS,
    };
    let room = (read_token_budget != usize::MAX).then_some(read_token_budget);
    let raised = room.filter(|&r| r > MAX_READ_TOKENS).map(|r| ReadLimits {
        bytes: (r as u64)
            .saturating_mul(BYTES_PER_TOKEN as u64 * ALLOW_LARGE_BYTES_PER_TOKEN)
            .max(MAX_READ_BYTES),
        tokens: r,
    });
    let limits = raised.filter(|_| opted).unwrap_or(defaults);
    let hint = |bytes: Option<u64>, tokens: Option<usize>| -> &'static str {
        if room.is_none() {
            return if opted { ALLOW_LARGE_UNAVAILABLE } else { "" };
        }
        let Some(r) = raised.filter(|_| !opted) else {
            return TOO_LARGE_FOR_ROOM;
        };
        if bytes.is_none_or(|b| b <= r.bytes) && tokens.is_none_or(|t| t <= r.tokens) {
            FITS_WITH_ALLOW_LARGE
        } else {
            TOO_LARGE_FOR_ROOM
        }
    };
    if limit.is_none() && size > limits.bytes {
        return Err(format!(
            "File content ({}) exceeds maximum allowed size ({}). {USE_OFFSET_LIMIT}{}",
            size_text(size),
            size_text(limits.bytes),
            hint(Some(size), None)
        ));
    }
    let max_selected = (MAX_READ_TOKENS as u64 * SELECTED_BYTES_PER_TOKEN)
        .max(raised.filter(|_| opted).map_or(0, |r| r.bytes));
    let (start, end) = (
        offset.saturating_sub(1),
        limit.map(|l| offset.saturating_sub(1).saturating_add(l)),
    );
    let (mut lines, mut selected, mut total) = (Vec::new(), 0_u64, 0_u64);
    for line in open()? {
        let mut line = line?;
        if total == 0 && line.starts_with('\u{feff}') {
            line.drain(..3);
        }
        if total >= start && end.is_none_or(|e| total < e) {
            selected += line.len() as u64 + u64::from(!lines.is_empty());
            if limit.is_some() && selected > max_selected {
                return Err(format!(
                    "The requested line range contains over {} of text, more than a read can return. Use a smaller limit \u{2014} or, if a single line is this large, no limit will fit it: search for specific content instead.{}",
                    size_text(max_selected),
                    hint(Some(selected), None)
                ));
            }
            lines.push(line);
        }
        total += 1;
    }
    let first = offset.max(1);
    let whole = start == 0 && end.is_none_or(|e| e >= total);
    let mut text = lines.join("\n");
    let tokens = text.len().div_ceil(BYTES_PER_TOKEN);
    let (mut banner, mut shown) = (None, lines.len());
    if tokens > limits.tokens {
        if offset > 1 || limit.is_some() {
            return Err(format!(
                "File content ({tokens} tokens) exceeds maximum allowed tokens ({}). {USE_OFFSET_LIMIT}{}",
                limits.tokens,
                hint(None, Some(tokens))
            ));
        }
        let cap = MAX_READ_TOKENS;
        let reason = if opted && limits.tokens > cap {
            format!(
                "allow_large had room for {} tokens this turn",
                limits.tokens
            )
        } else {
            format!("cap {cap}")
        };
        let per_token = (text.len() as f64 / tokens.max(1) as f64).max(0.5);
        let fits = |s: &str| s.len() as f64 / per_token <= cap as f64;
        let mut count = ((lines.len() as f64 * cap as f64 / tokens.max(1) as f64 * 0.85).floor()
            as usize)
            .clamp(1, lines.len().max(1));
        let mut page = lines[..count.min(lines.len())].join("\n");
        for _ in 0..6 {
            if fits(&page) || count <= 1 {
                break;
            }
            count = ((count as f64 * 0.7).floor() as usize).max(1);
            page = lines[..count].join("\n");
        }
        let hint = hint(None, Some(tokens));
        if !fits(&page) || page.trim().is_empty() {
            let mut chars = ((cap as f64 * per_token * 0.85).floor() as usize).max(1);
            for _ in 0..6 {
                page = text[..text.floor_char_boundary(chars)].to_owned();
                if fits(&page) {
                    break;
                }
                chars = ((chars as f64 * 0.7).floor() as usize).max(1);
            }
            banner = Some(format!(
                "{TRUNCATED}{file_path}: showing the first {} of {} characters ({tokens} tokens, {reason}); this file has very long lines and cannot be paginated by line. Use Grep to find a specific section, or Read with offset/limit to page through it.{hint} Do NOT answer from this excerpt alone if the answer may be elsewhere in the file.]",
                page.chars().count(),
                text.chars().count()
            ));
            shown = page.split('\n').count();
        } else {
            shown = count;
            if (count as u64) < total {
                banner = Some(format!(
                    "{TRUNCATED}{file_path}: showing lines 1-{count} of {total} total ({tokens} tokens, {reason}). Call Read with offset={} limit={count} for the next page, or Grep to find a specific section.{hint} Do NOT answer from this page alone if the answer may be further in the file.]",
                    count + 1
                ));
            }
        }
        text = page;
    }
    let mut out = if !text.is_empty() || (shown >= 1 && total > 1) {
        text.split('\n')
            .enumerate()
            .map(|(i, line)| format!("{}\t{line}", first + i as u64))
            .collect::<Vec<_>>()
            .join("\n")
    } else if shown >= 1 || total == 0 {
        "<system-reminder>Warning: the file exists but the contents are empty.</system-reminder>"
            .to_owned()
    } else {
        format!(
            "<system-reminder>Warning: the file exists but is shorter than the provided offset ({first}). The file has {total} lines.</system-reminder>"
        )
    };
    let whole = whole && banner.is_none();
    if let Some(banner) = banner {
        let _ = write!(out, "\n<system-reminder>{banner}</system-reminder>");
    }
    Ok((out, whole))
}

#[must_use]
pub fn binary(file_path: &str) -> Option<String> {
    let ext = file_path[file_path.rfind('.')?..].to_ascii_lowercase();
    BINARY_EXTENSIONS.contains(&ext.as_str()).then(|| {
        format!("This tool cannot read binary files. The file appears to be a binary {ext} file. Use a skill for this file type if one is available, or a shell command or script that can read the format.")
    })
}

pub fn definitions() -> Vec<Value> {
    ["Read", "Edit", "Write"]
        .into_iter()
        .map(crate::upstream::tool_value)
        .collect()
}

pub fn check(name: &str, input: &Value) -> Result<(), String> {
    let allowed: &[&str] = match name {
        "Read" => &["file_path", "offset", "limit", "pages", "allow_large"],
        "Write" => &["file_path", "content"],
        "Edit" => &["file_path", "old_string", "new_string", "replace_all"],
        _ => return Err(format!("unknown workspace tool: {name}")),
    };
    let fields = input
        .as_object()
        .ok_or("workspace input must be an object")?;
    if let Some(key) = fields.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(format!("unsupported {name} option: {key}"));
    }
    Ok(())
}

pub struct Edit<'a> {
    old: &'a str,
    new: &'a str,
    replace_all: bool,
}

impl<'a> Edit<'a> {
    pub fn parse(input: &'a Value) -> Result<Self, String> {
        let field = |k: &str| {
            input
                .get(k)
                .and_then(Value::as_str)
                .ok_or_else(|| format!("missing or invalid {k}"))
        };
        Ok(Self {
            old: field("old_string")?,
            new: field("new_string")?,
            replace_all: input
                .get("replace_all")
                .map_or(Some(false), Value::as_bool)
                .ok_or("invalid replace_all")?,
        })
    }

    #[must_use]
    pub const fn replace_all(&self) -> bool {
        self.replace_all
    }
    #[must_use]
    pub const fn creates(&self) -> bool {
        self.old.is_empty()
    }
    #[must_use]
    pub fn changes(&self) -> bool {
        self.old != self.new
    }

    pub fn apply(&self, content: &str) -> Result<(String, usize), String> {
        if self.creates() {
            if !content.trim().is_empty() {
                return Err("Cannot create new file - file already exists.".into());
            }
            return Ok((self.new.to_owned(), 1));
        }
        if self.old == self.new {
            return Err(UNCHANGED.into());
        }
        if crlf(content) {
            let old = self.old.replace("\r\n", "\n").replace('\n', "\r\n");
            let new = self.new.replace("\r\n", "\n").replace('\n', "\r\n");
            if old == new {
                return Err(UNCHANGED.into());
            }
            return self.replace(content, &old, &new);
        }
        self.replace(content, self.old, self.new)
    }

    fn replace(&self, content: &str, old: &str, new: &str) -> Result<(String, usize), String> {
        if !content.contains(old) {
            if let Some(actual) = quoted(content, old) {
                return self.replace_exact(content, actual, new);
            }
            if let Some(updated) = self.replace_fuzzy(content, old, new) {
                return Ok(updated);
            }
        }
        self.replace_exact(content, old, new)
    }

    fn replace_fuzzy(&self, content: &str, old: &str, new: &str) -> Option<(String, usize)> {
        let (wanted, _) = normalize_fuzzy_mapped(old);
        if wanted.is_empty() {
            return None;
        }
        let (normalized, byte_spans) = normalize_fuzzy_mapped(content);
        let spans: Vec<(usize, usize)> = normalized
            .match_indices(&wanted)
            .map(|(s, m)| (byte_spans[s].0, byte_spans[s + m.len() - 1].1))
            .collect();
        if spans.is_empty() || (spans.len() != 1 && !self.replace_all) {
            return None;
        }
        let (mut updated, mut cursor) = (String::with_capacity(content.len()), 0);
        for &(s, e) in &spans {
            updated.push_str(&content[cursor..s]);
            updated.push_str(new);
            cursor = e;
        }
        updated.push_str(&content[cursor..]);
        Some((updated, spans.len()))
    }

    fn replace_exact(
        &self,
        content: &str,
        old: &str,
        new: &str,
    ) -> Result<(String, usize), String> {
        let count = content.matches(old).count();
        if count == 0 {
            let mut msg = format!("String to replace not found in file.\nString: {}", self.old);
            if let Some(excerpt) = nearest_excerpt(content, self.old) {
                let _ = write!(msg, "\n\nNearest matching lines in file:\n{excerpt}");
            }
            return Err(msg);
        }
        if count != 1 && !self.replace_all {
            return Err(format!(
                "Found {count} matches of the string to replace, but replace_all is false. To replace all occurrences, set replace_all to true. To replace only one occurrence, please provide more context to uniquely identify the instance.\nString: {}",
                self.old
            ));
        }
        Ok((
            if self.replace_all {
                content.replace(old, new)
            } else {
                content.replacen(old, new, 1)
            },
            count,
        ))
    }
}

fn crlf(text: &str) -> bool {
    let breaks = nanocode_sys::memchr::count(b'\n', text.as_bytes());
    breaks > 0 && breaks == text.matches("\r\n").count()
}

const fn straight(ch: char) -> char {
    match ch {
        '\u{2018}' | '\u{2019}' => '\'',
        '\u{201C}' | '\u{201D}' => '"',
        other => other,
    }
}

fn quoted<'c>(content: &'c str, old: &str) -> Option<&'c str> {
    let wanted: String = old.chars().map(straight).collect();
    let normalized: String = content.chars().map(straight).collect();
    if normalized.matches(&wanted).count() != 1 {
        return None;
    }
    let start = normalized.get(..normalized.find(&wanted)?)?.chars().count();
    let mut offsets = content
        .char_indices()
        .map(|(i, _)| i)
        .chain([content.len()]);
    let begin = offsets.nth(start)?;
    let end = offsets.nth(old.chars().count() - 1)?;
    content.get(begin..end)
}

const fn is_horizontal_space(ch: char) -> bool {
    matches!(
        ch,
        ' ' | '\t' | '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}'
    )
}

const fn fuzzy_char(ch: char) -> char {
    match ch {
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
        other => other,
    }
}

fn normalize_fuzzy_mapped(text: &str) -> (String, Vec<(usize, usize)>) {
    let (mut norm, mut spans, mut offset) = (
        String::with_capacity(text.len()),
        Vec::with_capacity(text.len()),
        0,
    );
    for seg in text.split_inclusive('\n') {
        let (raw, has_nl) = seg.strip_suffix('\n').map_or((seg, false), |s| (s, true));
        let body = raw.strip_suffix('\r').unwrap_or(raw);
        for (rel, ch) in body.trim_end_matches(is_horizontal_space).char_indices() {
            let before = norm.len();
            norm.push(fuzzy_char(ch));
            spans.resize(
                spans.len() + norm.len() - before,
                (offset + rel, offset + rel + ch.len_utf8()),
            );
        }
        if has_nl {
            norm.push('\n');
            spans.push((offset + body.len(), offset + seg.len()));
        }
        offset += seg.len();
    }
    (norm, spans)
}

fn line_tokens(line: &str) -> Vec<String> {
    let collect = |iter: &mut dyn Iterator<Item = &str>| {
        let mut tokens = Vec::new();
        for part in iter {
            let lowered = part.to_ascii_lowercase();
            if !tokens.contains(&lowered) {
                tokens.push(lowered);
            }
        }
        tokens
    };
    let tokens = collect(
        &mut line
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .filter(|p| !p.is_empty()),
    );
    if !tokens.is_empty() {
        tokens
    } else {
        collect(&mut line.split_whitespace())
    }
}

fn nearest_excerpt(content: &str, old: &str) -> Option<String> {
    const MAX_LINES: usize = 6;
    const MAX_CHARS: usize = 500;
    let target = line_tokens(old.lines().find(|l| !l.trim().is_empty())?);
    if target.is_empty() {
        return None;
    }
    let lines: Vec<&str> = content.lines().collect();
    let (best_idx, _) = lines
        .iter()
        .enumerate()
        .filter_map(|(i, line)| {
            let tokens = line_tokens(line);
            let overlap = target.iter().filter(|t| tokens.contains(t)).count();
            (overlap > 0).then_some((i, overlap))
        })
        .fold(None, |best: Option<(usize, usize)>, item| {
            if best.is_none_or(|(_, s)| item.1 > s) {
                Some(item)
            } else {
                best
            }
        })?;
    let window = MAX_LINES.min(lines.len());
    let start = best_idx
        .saturating_sub(2)
        .min(lines.len().saturating_sub(window));
    let mut excerpt = lines[start..(start + window).min(lines.len())]
        .iter()
        .enumerate()
        .map(|(off, line)| format!("{}\t{line}", start + off + 1))
        .collect::<Vec<_>>()
        .join("\n");
    if excerpt.chars().count() > MAX_CHARS {
        let cut = excerpt
            .char_indices()
            .nth(MAX_CHARS - 3)
            .map_or(excerpt.len(), |(i, _)| i);
        excerpt.truncate(cut);
        excerpt.push_str("...");
    }
    Some(excerpt)
}

#[must_use]
pub fn reads_first(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    READS_FIRST
        .split(' ')
        .filter_map(|e| e.split_once(':'))
        .find(|&(name, flags)| {
            let bare = flags.as_bytes()[0] == b'1';
            model.match_indices(name).any(|(at, _)| {
                if !bare {
                    return true;
                }
                let rest = &model.as_bytes()[at + name.len()..];
                !(rest.first() == Some(&b'-')
                    && rest.get(1).is_some_and(u8::is_ascii_digit)
                    && !rest.get(2).is_some_and(u8::is_ascii_digit))
            })
        })
        .is_some_and(|(_, flags)| flags.as_bytes()[1] == b'1')
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Known {
    Current,
    Unread,
    Stale,
}

#[must_use]
pub fn edited(shown: &str, replace_all: bool) -> String {
    edited_with(shown, replace_all, Known::Current)
}

#[must_use]
pub fn edited_with(shown: &str, replace_all: bool, known: Known) -> String {
    let note = match known {
        Known::Current => FILE_STATE,
        Known::Unread => "",
        Known::Stale => STALE,
    };
    if replace_all {
        format!(
            "The file {shown} has been updated. All occurrences were successfully replaced.{note}"
        )
    } else {
        format!("The file {shown} has been updated successfully.{note}")
    }
}

#[must_use]
pub fn written(shown: &str, existed: bool) -> String {
    if existed {
        format!("The file {shown} has been updated successfully.{FILE_STATE}")
    } else {
        format!("File created successfully at: {shown}{FILE_STATE}")
    }
}
