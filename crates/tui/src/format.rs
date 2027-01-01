use crate::unicode;
use std::{borrow::Cow, env, fmt::Write as _, path::Path};

pub fn normalize_line_endings(text: &str) -> Cow<'_, str> {
    if !text.contains('\r') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find('\r') {
        out.push_str(&rest[..i]);
        out.push('\n');
        rest = rest[i + 1..].strip_prefix('\n').unwrap_or(&rest[i + 1..]);
    }
    out.push_str(rest);
    Cow::Owned(out)
}

pub fn sanitize_terminal_text(text: &str) -> Cow<'_, str> {
    sanitize(text, '\n', "    ", false)
}

pub fn sanitize_terminal_text_inline(text: &str) -> Cow<'_, str> {
    sanitize(text, ' ', "    ", false)
}

pub fn strip_terminal_controls(text: &str) -> Cow<'_, str> {
    sanitize(text, '\n', "\t", false)
}

pub fn escape_terminal_controls(text: &str) -> Cow<'_, str> {
    sanitize(text, '\n', "    ", true)
}

pub fn escape_terminal_controls_inline(text: &str) -> Cow<'_, str> {
    sanitize(text, ' ', "    ", true)
}

fn sanitize<'a>(text: &'a str, line_break: char, tab: &str, show_controls: bool) -> Cow<'a, str> {
    let mut offset = 0;
    while offset < text.len() {
        offset += crate::text::control_prefix(&text[offset..], line_break == '\n');
        let Some(ch) = text[offset..].chars().next() else {
            return Cow::Borrowed(text);
        };
        if ch.is_control() {
            break;
        }
        offset += ch.len_utf8();
    }
    if offset == text.len() {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..offset]);
    let mut chars = text[offset..].chars();
    loop {
        let rest = chars.as_str();
        let len = crate::text::control_prefix(rest, line_break == '\n');
        out.push_str(&rest[..len]);
        chars = rest[len..].chars();
        let Some(ch) = chars.next() else {
            break;
        };
        match ch {
            ch if show_controls && ch.is_control() && !matches!(ch, '\r' | '\n' | '\t') => {
                let code = u32::from(ch);
                let _ = if code < 0x80 {
                    write!(out, "\\x{code:02x}")
                } else {
                    write!(out, "\\u{{{code:x}}}")
                };
            }
            '\u{1b}' => skip_escape(&mut chars),
            '\u{9b}' => skip_csi(&mut chars),
            '\r' => {
                if chars.as_str().starts_with('\n') {
                    chars.next();
                }
                out.push(line_break);
            }
            '\n' => out.push(line_break),
            '\t' => out.push_str(tab),
            ch if ch.is_control() => out.push('\u{FFFD}'),
            ch => out.push(ch),
        }
    }
    Cow::Owned(out)
}

fn skip_escape(chars: &mut std::str::Chars<'_>) {
    match chars.next() {
        Some('[') => skip_csi(chars),
        Some(']' | 'P' | 'X' | '^' | '_') => {
            let rest = chars.as_str();
            if let Some(i) = memchr::memchr2(0x07, 0x1b, rest.as_bytes()) {
                let mut end = i + 1;
                if rest.as_bytes()[i] == 0x1b && rest.as_bytes().get(end) == Some(&b'\\') {
                    end += 1;
                }
                *chars = rest[end..].chars();
            } else {
                *chars = "".chars();
            }
        }
        Some(' '..='/') => {
            while chars.as_str().starts_with(|c| (' '..='/').contains(&c)) {
                chars.next();
            }
            chars.next();
        }
        _ => {}
    }
}

fn skip_csi(chars: &mut std::str::Chars<'_>) {
    let rest = chars.as_str();
    let end = rest
        .as_bytes()
        .iter()
        .position(|b| !(b' '..=b'?').contains(b))
        .unwrap_or(rest.len());
    *chars = rest[end..].chars();
    if chars.as_str().starts_with(|c| ('@'..='~').contains(&c)) {
        chars.next();
    }
}

pub fn terminal_text_width(text: &str) -> usize {
    if crate::text::ascii_prefix(text, false) == text.len() {
        return text.len();
    }
    unicode::graphemes(text)
        .map(|g| match g {
            "\t" => 4,
            g if g.contains(char::is_control) => 1,
            g => unicode::width(g),
        })
        .sum()
}

pub fn format_duration(nanoseconds: u64) -> String {
    if nanoseconds >= 1_000_000_000 {
        let tenths = duration_display_tick(nanoseconds).saturating_sub(1_000);
        return format!("{}.{:01}s", tenths / 10, tenths % 10);
    }
    format!("{}ms", duration_display_tick(nanoseconds))
}

pub fn format_turn_duration(nanoseconds: u64) -> String {
    let secs = nanoseconds / 1_000_000_000;
    let mut parts = Vec::new();
    for (value, unit) in [
        (secs / 86_400, "d"),
        (secs % 86_400 / 3_600, "h"),
        (secs % 3_600 / 60, "m"),
    ] {
        if value > 0 {
            parts.push(format!("{value}{unit}"));
        }
    }
    parts.push(format!("{}s", secs % 60));
    parts.join(" ")
}

pub const fn duration_display_tick(nanoseconds: u64) -> u64 {
    if nanoseconds < 1_000_000_000 {
        return nanoseconds / 1_000_000;
    }
    1_000_u64.saturating_add(nanoseconds.saturating_add(50_000_000) / 100_000_000)
}

pub fn humanize_tool(name: &str) -> String {
    name.trim_start_matches("mcp__")
        .replace("__", " · ")
        .replace('_', " ")
}

pub fn shorten_home(path: &Path) -> String {
    let Some(home) = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(std::path::PathBuf::from)
    else {
        return path.display().to_string();
    };
    if path == home {
        "~".to_owned()
    } else if let Ok(rel) = path.strip_prefix(&home) {
        format!("~/{}", rel.display())
    } else {
        path.display().to_string()
    }
}
