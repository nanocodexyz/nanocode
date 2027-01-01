use super::html::{self, Data, Tree};

const BLOCK: &str = "address article aside audio blockquote body canvas center dd dir div dl dt fieldset figcaption figure footer form frameset h1 h2 h3 h4 h5 h6 header hgroup hr html isindex li main menu nav noframes noscript ol output p pre section table tbody td tfoot th thead tr ul";
const VOID: &str =
    "area base br col command embed hr img input keygen link meta param source track wbr";
const MEANINGFUL: &str = "a table thead tbody tfoot th td iframe script audio video";
const REMOVED: &str = "style script noscript iframe";
const TRUNCATED: &str = "\n\n[Content truncated due to length...]";
const TICK: char = '\x60';

fn has(list: &str, name: &str) -> bool {
    list.split(' ').any(|t| t == name)
}

fn is_block(tree: &Tree, node: usize) -> bool {
    tree.html(node).is_some_and(|n| has(BLOCK, n))
}

fn is_void(tree: &Tree, node: usize) -> bool {
    tree.html(node).is_some_and(|n| has(VOID, n))
}

fn is_pre(tree: &Tree, node: usize) -> bool {
    tree.html(node) == Some("pre")
}

const fn ascii_space(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\r' | '\n')
}

const fn terminator(ch: char) -> bool {
    matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

const fn js_space(ch: char) -> bool {
    matches!(
        ch,
        '\t' | '\n' | '\u{B}' | '\u{C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

pub fn markdown(page: &str, limit: usize) -> String {
    let cut = utf16_prefix(page, limit);
    let (mut tree, root) = html::parse(&page[..cut]);
    collapse(&mut tree, root);
    let mut out = Converter { tree: &tree }
        .children(root, false)
        .trim_start_matches(['\t', '\r', '\n'])
        .trim_end_matches(js_space)
        .to_owned();
    if cut < page.len() {
        out.push_str(TRUNCATED);
    }
    out
}

pub fn bound(text: String, limit: usize) -> String {
    let cut = utf16_prefix(&text, limit);
    if cut == text.len() {
        text
    } else {
        format!("{}{TRUNCATED}", &text[..cut])
    }
}

fn utf16_prefix(text: &str, limit: usize) -> usize {
    let mut units = 0;
    for (at, ch) in text.char_indices() {
        units += ch.len_utf16();
        if units > limit {
            return at;
        }
    }
    text.len()
}

fn join(output: String, addition: &str) -> String {
    let (kept, rest) = (
        output.trim_end_matches('\n'),
        addition.trim_start_matches('\n'),
    );
    let nl = (output.len() - kept.len())
        .max(addition.len() - rest.len())
        .min(2);
    format!("{kept}{}{rest}", &"\n\n"[..nl])
}

fn trim_end_space(tree: &mut Tree, node: usize) {
    if let Data::Text(v) = &mut tree.nodes[node].data
        && v.ends_with(' ')
    {
        v.pop();
    }
}

fn collapse_children(tree: &mut Tree, parent: usize, prev: &mut Option<usize>, keep: &mut bool) {
    let mut i = 0;
    while i < tree.nodes[parent].children.len() {
        let node = tree.nodes[parent].children[i];
        match &tree.nodes[node].data {
            Data::Text(text) => {
                let (mut out, mut ws) = (String::with_capacity(text.len()), false);
                for ch in text.chars() {
                    if ascii_space(ch) {
                        if !ws {
                            out.push(' ');
                        }
                        ws = true;
                    } else {
                        out.push(ch);
                        ws = false;
                    }
                }
                let strip = prev.is_none_or(
                    |t| matches!(&tree.nodes[t].data, Data::Text(v) if v.ends_with(' ')),
                );
                if strip && !*keep && out.starts_with(' ') {
                    out.remove(0);
                }
                if out.is_empty() {
                    tree.detach(node);
                    continue;
                }
                tree.nodes[node].data = Data::Text(out);
                *prev = Some(node);
            }
            Data::Element { .. } => {
                if is_block(tree, node) || tree.html(node) == Some("br") {
                    if let Some(t) = *prev {
                        trim_end_space(tree, t);
                    }
                    (*prev, *keep) = (None, false);
                } else if is_void(tree, node) || is_pre(tree, node) {
                    (*prev, *keep) = (None, true);
                } else if prev.is_some() {
                    *keep = false;
                }
                if !is_pre(tree, node) {
                    collapse_children(tree, node, prev, keep);
                }
            }
            Data::Comment => {
                tree.detach(node);
                continue;
            }
        }
        i += 1;
    }
}

fn collapse(tree: &mut Tree, root: usize) {
    if tree.nodes[root].children.is_empty() || is_pre(tree, root) {
        return;
    }
    let (mut prev, mut keep) = (None, false);
    collapse_children(tree, root, &mut prev, &mut keep);
    if let Some(t) = prev {
        trim_end_space(tree, t);
        if matches!(&tree.nodes[t].data, Data::Text(v) if v.is_empty()) {
            tree.detach(t);
        }
    }
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(ch, '\\' | '*' | TICK | '[' | ']' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    if out.starts_with('-') || out.starts_with("+ ") || out.starts_with('=') {
        out.insert(0, '\\');
    } else if out.starts_with('#') {
        let h = out.bytes().take_while(|&b| b == b'#').count();
        if h <= 6 && out[h..].starts_with(' ') {
            out.insert(0, '\\');
        }
    }
    if out.starts_with("~~~") || out.starts_with('>') {
        out.insert(0, '\\');
    }
    let d = out.bytes().take_while(u8::is_ascii_digit).count();
    if d > 0 && out[d..].starts_with(". ") {
        out.insert(d, '\\');
    }
    out
}

fn clean_attribute(value: Option<&str>) -> String {
    let Some(value) = value else {
        return String::new();
    };
    let (mut out, mut chars) = (String::with_capacity(value.len()), value.chars().peekable());
    while let Some(ch) = chars.next() {
        if ch == '\n' {
            while chars.peek().is_some_and(|&n| js_space(n)) {
                chars.next();
            }
        }
        out.push(ch);
    }
    out
}

fn fmt_title(value: Option<&str>, escape_quotes: bool) -> String {
    let t = clean_attribute(value);
    if t.is_empty() {
        t
    } else if escape_quotes {
        format!(" \"{}\"", t.replace('"', "\\\""))
    } else {
        format!(" \"{t}\"")
    }
}

fn js_number(text: &str) -> f64 {
    let text = text.trim_matches(js_space);
    if text.is_empty() {
        return 0.0;
    }
    let lower = text.to_ascii_lowercase();
    for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if let Some(d) = lower.strip_prefix(prefix) {
            if d.is_empty() || !d.chars().all(|c| c.is_digit(radix)) {
                return f64::NAN;
            }
            return d.chars().fold(0.0, |v, c| {
                v * f64::from(radix) + f64::from(c.to_digit(radix).unwrap_or(0))
            });
        }
    }
    let u = text.strip_prefix(['+', '-']).unwrap_or(text);
    if u == "Infinity" {
        return if text.starts_with('-') {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        };
    }
    let valid = u
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-'))
        && u.chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit() || c == '.');
    if valid {
        text.parse().unwrap_or(f64::NAN)
    } else {
        f64::NAN
    }
}

fn js_number_text(value: f64) -> String {
    if value.is_nan() {
        "NaN".into()
    } else if value.is_infinite() {
        if value > 0.0 { "Infinity" } else { "-Infinity" }.into()
    } else if value.fract() == 0.0 && value.abs() < 1e21 {
        format!("{value:.0}")
    } else {
        format!("{value}")
    }
}

fn has_descendant(tree: &Tree, node: usize, names: &str) -> bool {
    tree.nodes[node]
        .children
        .iter()
        .any(|&c| tree.html(c).is_some_and(|n| has(names, n)) || has_descendant(tree, c, names))
}

fn inline_code(content: &str) -> String {
    if content.is_empty() {
        return String::new();
    }
    let code = content.replace("\r\n", " ").replace(['\r', '\n'], " ");
    let padded = code.starts_with(TICK) || code.ends_with(TICK) || {
        let chars: Vec<char> = code.chars().collect();
        chars.len() >= 3 && chars[0] == ' ' && chars[chars.len() - 1] == ' ' && {
            let mid = &chars[1..chars.len() - 1];
            match mid.iter().filter(|&&c| terminator(c)).count() {
                0 => mid.iter().any(|&c| c != ' '),
                1 => true,
                _ => false,
            }
        }
    };
    let pad = if padded { " " } else { "" };
    let runs: Vec<usize> = code
        .split(|c| c != TICK)
        .filter(|r| !r.is_empty())
        .map(str::len)
        .collect();
    let fence = TICK
        .to_string()
        .repeat((1..).find(|w| !runs.contains(w)).unwrap_or(1));
    format!("{fence}{pad}{code}{pad}{fence}")
}

struct Converter<'a> {
    tree: &'a Tree,
}

impl Converter<'_> {
    fn children(&self, parent: usize, code: bool) -> String {
        let mut out = String::new();
        let siblings = &self.tree.nodes[parent].children;
        for (i, &child) in siblings.iter().enumerate() {
            let add = match &self.tree.nodes[child].data {
                Data::Text(t) if code => t.clone(),
                Data::Text(t) => escape(t),
                Data::Element { .. } => self.element(child, siblings, i, code),
                Data::Comment => String::new(),
            };
            out = join(out, &add);
        }
        out
    }

    fn spaced(&self, sibling: Option<usize>, left: bool) -> bool {
        let Some(s) = sibling else { return false };
        let check = |t: &str| {
            if left {
                t.ends_with(' ')
            } else {
                t.starts_with(' ')
            }
        };
        match &self.tree.nodes[s].data {
            Data::Text(t) => check(t),
            Data::Element { .. } if !is_block(self.tree, s) => check(&self.tree.text_content(s)),
            _ => false,
        }
    }

    fn element(&self, node: usize, siblings: &[usize], pos: usize, parent_code: bool) -> String {
        let tree = self.tree;
        let code = tree.html(node) == Some("code") || parent_code;
        let block = is_block(tree, node);
        let prev = pos.checked_sub(1).map(|i| siblings[i]);
        let next = siblings.get(pos + 1).copied();
        let (lead, trail) = if block {
            (String::new(), String::new())
        } else {
            let text = tree.text_content(node);
            let le = text.len() - text.trim_start_matches(js_space).len();
            let (l, t) = if le == text.len() {
                (text.as_str(), "")
            } else {
                (&text[..le], &text[text.trim_end_matches(js_space).len()..])
            };
            let (la, ta) = (
                l.len() - l.trim_start_matches(ascii_space).len(),
                t.len() - t.trim_end_matches(ascii_space).len(),
            );
            let lead = if la > 0 && self.spaced(prev, true) {
                &l[la..]
            } else {
                l
            };
            let trail = if ta > 0 && self.spaced(next, false) {
                &t[..t.len() - ta]
            } else {
                t
            };
            (lead.to_owned(), trail.to_owned())
        };
        let mut content = self.children(node, code);
        if !lead.is_empty() || !trail.is_empty() {
            content = content.trim_matches(js_space).to_owned();
        }
        let blank = !is_void(tree, node)
            && !tree.html(node).is_some_and(|n| has(MEANINGFUL, n))
            && tree.text_content(node).chars().all(js_space)
            && !has_descendant(tree, node, VOID)
            && !has_descendant(tree, node, MEANINGFUL);
        let replaced = if blank {
            if block {
                "\n\n".to_owned()
            } else {
                String::new()
            }
        } else {
            self.replace(node, next.is_some(), siblings.len() == 1, content, block)
        };
        format!("{lead}{replaced}{trail}")
    }

    fn replace(
        &self,
        node: usize,
        has_next: bool,
        only_child: bool,
        content: String,
        block: bool,
    ) -> String {
        let tree = self.tree;
        let name = tree.element(node).map(|(n, _)| n).unwrap_or_default();
        let (html, parent) = (tree.html(node), tree.nodes[node].parent);
        let first = tree.nodes[node].children.first().copied();
        match name {
            "p" => format!("\n\n{content}\n\n"),
            "br" => "  \n".into(),
            "hr" => "\n\n* * *\n\n".into(),
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                let level = usize::from(name.as_bytes()[1] - b'0');
                if level < 3 {
                    format!(
                        "\n\n{content}\n{}\n\n",
                        if level == 1 { "=" } else { "-" }.repeat(content.encode_utf16().count())
                    )
                } else {
                    format!("\n\n{} {content}\n\n", "#".repeat(level))
                }
            }
            "blockquote" => {
                let mut quoted = String::from("> ");
                for ch in content.trim_matches('\n').chars() {
                    quoted.push(ch);
                    if terminator(ch) {
                        quoted.push_str("> ");
                    }
                }
                format!("\n\n{quoted}\n\n")
            }
            "ul" | "ol" => {
                let last_el = parent.and_then(|p| {
                    tree.nodes[p]
                        .children
                        .iter()
                        .rev()
                        .copied()
                        .find(|&c| tree.element(c).is_some())
                });
                if parent.is_some_and(|p| tree.html(p) == Some("li")) && last_el == Some(node) {
                    format!("\n{content}")
                } else {
                    format!("\n\n{content}\n\n")
                }
            }
            "li" => {
                let body = content.trim_start_matches('\n');
                let kept = body.trim_end_matches('\n');
                let body = format!("{kept}{}", if kept.len() < body.len() { "\n" } else { "" })
                    .replace('\n', "\n    ");
                let prefix = if let Some(p) = parent
                    && tree.html(p) == Some("ol")
                {
                    let idx = tree.nodes[p]
                        .children
                        .iter()
                        .copied()
                        .filter(|&c| tree.element(c).is_some())
                        .position(|c| c == node)
                        .unwrap_or(0);
                    let num = match tree.attribute(p, "start").filter(|s| !s.is_empty()) {
                        Some(start) => js_number_text(js_number(start) + idx as f64),
                        None => (idx + 1).to_string(),
                    };
                    format!("{num}.  ")
                } else {
                    "*   ".to_owned()
                };
                format!(
                    "{prefix}{body}{}",
                    if has_next && !body.ends_with('\n') {
                        "\n"
                    } else {
                        ""
                    }
                )
            }
            "pre" if html == Some("pre") && first.is_some_and(|f| tree.html(f) == Some("code")) => {
                format!(
                    "\n\n    {}\n\n",
                    tree.text_content(first.expect("checked"))
                        .replace('\n', "\n    ")
                )
            }
            "a" if html == Some("a")
                && tree.attribute(node, "href").is_some_and(|h| !h.is_empty()) =>
            {
                let href = tree
                    .attribute(node, "href")
                    .unwrap_or_default()
                    .replace('(', "\\(")
                    .replace(')', "\\)");
                format!(
                    "[{content}]({href}{})",
                    fmt_title(tree.attribute(node, "title"), true)
                )
            }
            "em" | "i" | "strong" | "b" => {
                if content.trim_matches(js_space).is_empty() {
                    String::new()
                } else {
                    let m = if matches!(name, "em" | "i") {
                        "_"
                    } else {
                        "**"
                    };
                    format!("{m}{content}{m}")
                }
            }
            "code"
                if html == Some("code")
                    && !(only_child && parent.is_some_and(|p| tree.html(p) == Some("pre"))) =>
            {
                inline_code(&content)
            }
            "img" => {
                let src = tree.attribute(node, "src").unwrap_or_default();
                if src.is_empty() {
                    String::new()
                } else {
                    format!(
                        "![{}]({src}{})",
                        clean_attribute(tree.attribute(node, "alt")),
                        fmt_title(tree.attribute(node, "title"), false)
                    )
                }
            }
            _ if has(REMOVED, name) => String::new(),
            _ if block => format!("\n\n{content}\n\n"),
            _ => content,
        }
    }
}
