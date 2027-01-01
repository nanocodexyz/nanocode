#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Word,
    Punct,
    Literal,
    Comment,
    Newline,
}

#[derive(Clone, Copy, Debug)]
struct Token<'a> {
    kind: Kind,
    text: &'a str,
    spaced: bool,
}

const REGEX_KEYWORDS: [&str; 14] = [
    "return",
    "typeof",
    "instanceof",
    "in",
    "of",
    "new",
    "delete",
    "void",
    "throw",
    "case",
    "do",
    "else",
    "await",
    "yield",
];

const BLOCK_CONTINUATIONS: [&str; 4] = ["else", "catch", "finally", "while"];

pub fn beautify(source: &str, indent: &str) -> String {
    let _span =
        nanocode_trace::info_span!("tui.code.beautify", text.bytes = source.len()).entered();
    let (tokens, _) = scan(source, 0, false);
    let lines = split_lines(&tokens);
    render(&lines, indent)
}

fn scan(source: &str, start: usize, nested: bool) -> (Vec<Token<'_>>, usize) {
    let bytes = source.as_bytes();
    let mut tokens: Vec<Token<'_>> = Vec::new();
    let (mut i, mut spaced, mut depth) = (start, false, 0_usize);
    while i < bytes.len() {
        let s = i;
        let kind = match bytes[i] {
            b'\n' => {
                i += 1;
                Kind::Newline
            }
            b' ' | b'\t' | b'\r' | b'\x0c' => {
                i += 1;
                spaced = true;
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                i = source[i..].find('\n').map_or(bytes.len(), |e| i + e);
                Kind::Comment
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = source[i + 2..]
                    .find("*/")
                    .map_or(bytes.len(), |e| i + e + 4);
                Kind::Comment
            }
            b'/' if regex_allowed(&tokens) => {
                i = scan_regex(bytes, i);
                Kind::Literal
            }
            b'"' | b'\'' => {
                i = scan_string(bytes, i);
                Kind::Literal
            }
            b'`' => {
                i = scan_template(source, i);
                Kind::Literal
            }
            b if is_word(b) => {
                while i < bytes.len() && is_word(bytes[i]) {
                    i += 1;
                }
                Kind::Word
            }
            b'{' if nested => {
                depth += 1;
                i += 1;
                Kind::Punct
            }
            b'}' if nested => {
                i += 1;
                if depth == 0 {
                    return (tokens, i);
                }
                depth -= 1;
                Kind::Punct
            }
            _ => {
                i += source[i..].chars().next().map_or(1, char::len_utf8);
                Kind::Punct
            }
        };
        tokens.push(Token {
            kind,
            text: &source[s..i],
            spaced,
        });
        spaced = false;
    }
    (tokens, bytes.len())
}

const fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

fn regex_allowed(tokens: &[Token<'_>]) -> bool {
    let prev = tokens
        .iter()
        .rev()
        .find(|t| !matches!(t.kind, Kind::Newline | Kind::Comment));
    match prev {
        None => true,
        Some(t) => match t.kind {
            Kind::Punct if t.text == ")" => closes_control_header(tokens),
            Kind::Punct => t.text != "]",
            Kind::Word => REGEX_KEYWORDS.contains(&t.text),
            _ => false,
        },
    }
}

fn closes_control_header(tokens: &[Token<'_>]) -> bool {
    let mut depth = 0_usize;
    for (i, t) in tokens.iter().enumerate().rev() {
        if t.kind != Kind::Punct {
            continue;
        }
        if t.text == ")" {
            depth += 1;
        } else if t.text == "(" {
            depth -= 1;
            if depth == 0 {
                return tokens[..i]
                    .iter()
                    .rev()
                    .find(|t| !matches!(t.kind, Kind::Newline | Kind::Comment))
                    .is_some_and(|t| {
                        t.kind == Kind::Word && matches!(t.text, "if" | "while" | "for" | "with")
                    });
            }
        }
    }
    false
}

const fn scan_regex(bytes: &[u8], start: usize) -> usize {
    let (mut i, mut class) = (start + 1, false);
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 1,
            b'[' => class = true,
            b']' => class = false,
            b'/' if !class => {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                    i += 1;
                }
                return i;
            }
            b'\n' => return i,
            _ => {}
        }
        i += 1;
    }
    bytes.len()
}

fn scan_string(bytes: &[u8], start: usize) -> usize {
    let quote = bytes[start];
    let mut i = start + 1;
    while let Some(off) = memchr::memchr3(b'\\', b'\n', quote, &bytes[i..]) {
        i += off;
        match bytes[i] {
            b'\\' => i = (i + 2).min(bytes.len()),
            b'\n' => return i,
            _ => return i + 1,
        }
    }
    bytes.len()
}

fn scan_template(source: &str, start: usize) -> usize {
    let bytes = source.as_bytes();
    let mut i = start + 1;
    while let Some(off) = memchr::memchr3(b'\\', b'`', b'$', &bytes[i..]) {
        i += off;
        match bytes[i] {
            b'\\' => i = (i + 1).min(bytes.len() - 1),
            b'`' => return i + 1,
            b'$' if bytes.get(i + 1) == Some(&b'{') => {
                i = scan(source, i + 2, true).1;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    bytes.len()
}

fn is_open(t: &Token<'_>) -> bool {
    t.kind == Kind::Punct && matches!(t.text, "(" | "[" | "{")
}

fn is_close(t: &Token<'_>) -> bool {
    t.kind == Kind::Punct && matches!(t.text, ")" | "]" | "}")
}

fn split_lines<'a>(tokens: &[Token<'a>]) -> Vec<Vec<Token<'a>>> {
    let mut block = vec![false; tokens.len()];
    let mut closes = vec![None; tokens.len()];
    let mut open_stack = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        if is_open(t) {
            open_stack.push(i);
        } else if is_close(t) {
            closes[i] = open_stack.pop();
        } else if t.kind == Kind::Punct
            && t.text == ";"
            && let Some(&o) = open_stack.last()
            && tokens[o].text == "{"
        {
            block[o] = true;
        }
    }
    let mut stack = Vec::new();
    let mut lines = vec![Vec::new()];
    let mut break_after = false;
    for (i, t) in tokens.iter().enumerate() {
        if t.kind == Kind::Newline {
            let open_empty = lines.last().is_some_and(Vec::is_empty);
            let prev_empty = lines.len() < 2 || lines[lines.len() - 2].is_empty();
            if !open_empty || !prev_empty {
                lines.push(Vec::new());
            }
            break_after = false;
            continue;
        }
        let line_empty = lines.last().is_some_and(Vec::is_empty);
        let closes_block = is_close(t) && closes[i].is_some_and(|o| block[o]);
        let after_close = i
            .checked_sub(1)
            .is_some_and(|p| closes[p].is_some_and(|o| block[o]));
        let continues = t.kind == Kind::Comment && !t.text.starts_with("/*")
            || is_close(t) && !closes_block
            || t.kind == Kind::Punct && matches!(t.text, ";" | "," | ")")
            || after_close
                && (t.kind == Kind::Punct && matches!(t.text, "." | ")" | "]" | ",")
                    || t.kind == Kind::Word && BLOCK_CONTINUATIONS.contains(&t.text));
        if !line_empty && (closes_block || break_after && !continues) {
            lines.push(Vec::new());
        }
        if let Some(line) = lines.last_mut() {
            line.push(*t);
        }
        break_after = false;
        if is_open(t) {
            stack.push(t.text);
            break_after = t.text == "{" && block[i];
        } else if is_close(t) {
            stack.pop();
            break_after = closes_block;
        } else if t.kind == Kind::Punct && t.text == ";" && stack.last().is_none_or(|&o| o == "{") {
            break_after = true;
        }
    }
    while lines.last().is_some_and(Vec::is_empty) {
        lines.pop();
    }
    lines
}

fn render(lines: &[Vec<Token<'_>>], indent: &str) -> String {
    let mut out = String::new();
    let mut stack: Vec<usize> = Vec::new();
    for (num, line) in lines.iter().enumerate() {
        if num > 0 {
            out.push('\n');
        }
        if line.is_empty() {
            continue;
        }
        let leading = line.iter().take_while(|t| is_close(t)).count();
        stack.truncate(stack.len().saturating_sub(leading));
        let mut depth = stack.chunk_by(|a, b| a == b).count();
        if leading == 0 && continuation(line) {
            depth += 1;
        }
        for _ in 0..depth {
            out.push_str(indent);
        }
        for (pos, t) in line.iter().enumerate() {
            if pos > 0 && t.spaced {
                out.push(' ');
            }
            out.push_str(t.text);
            if pos >= leading {
                if is_open(t) {
                    stack.push(num);
                } else if is_close(t) {
                    stack.pop();
                }
            }
        }
    }
    out
}

fn continuation(line: &[Token<'_>]) -> bool {
    let Some(first) = line.first().filter(|t| t.kind == Kind::Punct) else {
        return false;
    };
    let second = line
        .get(1)
        .filter(|t| !t.spaced && t.kind == Kind::Punct)
        .map(|t| t.text);
    matches!(
        (first.text, second),
        (".", None | Some("#")) | ("?" | ":", _) | ("&", Some("&")) | ("|", Some("|"))
    )
}
