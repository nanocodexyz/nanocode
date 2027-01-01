use super::entities;

type Attrs = Vec<(String, String)>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Space {
    Html,
    MathMl,
    Svg,
}

#[derive(Debug)]
pub(super) enum Data {
    Comment,
    Element {
        attributes: Attrs,
        name: String,
        space: Space,
    },
    Text(String),
}

#[derive(Debug)]
pub(super) struct Node {
    pub(super) children: Vec<usize>,
    pub(super) content: Option<usize>,
    pub(super) data: Data,
    pub(super) parent: Option<usize>,
}

#[derive(Debug, Default)]
pub(super) struct Tree {
    pub(super) nodes: Vec<Node>,
}

impl Tree {
    fn create(&mut self, data: Data) -> usize {
        self.nodes.push(Node {
            children: Vec::new(),
            content: None,
            data,
            parent: None,
        });
        self.nodes.len() - 1
    }

    pub(super) fn detach(&mut self, child: usize) {
        if let Some(parent) = self.nodes[child].parent.take()
            && let Some(pos) = self.nodes[parent].children.iter().position(|&c| c == child)
        {
            self.nodes[parent].children.remove(pos);
        }
    }

    fn attach(&mut self, parent: usize, child: usize, before: Option<usize>) {
        self.detach(child);
        self.nodes[child].parent = Some(parent);
        let list = &mut self.nodes[parent].children;
        match before.and_then(|r| list.iter().position(|&c| c == r)) {
            Some(pos) => list.insert(pos, child),
            None => list.push(child),
        }
    }

    pub(super) fn element(&self, node: usize) -> Option<(&str, Space)> {
        match &self.nodes[node].data {
            Data::Element { name, space, .. } => Some((name, *space)),
            _ => None,
        }
    }

    pub(super) fn html(&self, node: usize) -> Option<&str> {
        self.element(node)
            .and_then(|(n, s)| (s == Space::Html).then_some(n))
    }

    fn is(&self, node: usize, name: &str) -> bool {
        self.html(node) == Some(name)
    }

    fn is_in(&self, node: usize, list: &str) -> bool {
        self.html(node).is_some_and(|n| has(list, n))
    }

    fn math_text(&self, node: usize) -> bool {
        matches!(self.element(node), Some((n, Space::MathMl)) if has(MATH_TEXT, n))
    }

    pub(super) fn attribute(&self, node: usize, key: &str) -> Option<&str> {
        match &self.nodes[node].data {
            Data::Element { attributes, .. } => attributes
                .iter()
                .find(|(n, _)| n == key)
                .map(|(_, v)| v.as_str()),
            _ => None,
        }
    }

    pub(super) fn text_content(&self, node: usize) -> String {
        fn collect(tree: &Tree, node: usize, out: &mut String) {
            match &tree.nodes[node].data {
                Data::Text(t) => out.push_str(t),
                Data::Element { .. } => {
                    for &c in &tree.nodes[node].children {
                        collect(tree, c, out);
                    }
                }
                Data::Comment => {}
            }
        }
        let mut out = String::new();
        collect(self, node, &mut out);
        out
    }

    fn insert_text(&mut self, parent: usize, text: &str, before: Option<usize>) {
        let list = &self.nodes[parent].children;
        let prev = match before {
            Some(r) => list
                .iter()
                .position(|&c| c == r)
                .and_then(|p| p.checked_sub(1))
                .map(|p| list[p]),
            None => list.last().copied(),
        };
        if let Some(p) = prev
            && let Data::Text(existing) = &mut self.nodes[p].data
        {
            existing.push_str(text);
            return;
        }
        let node = self.create(Data::Text(text.to_owned()));
        self.attach(parent, node, before);
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Mode {
    #[default]
    Body,
    Caption,
    Cell,
    ColumnGroup,
    Row,
    Select,
    SelectInTable,
    Table,
    TableBody,
    Template,
    Text,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum State {
    #[default]
    Data,
    Plaintext,
    RawText,
    Rcdata,
}

enum Token {
    Comment,
    End(String),
    Start(String, Attrs, bool),
    Text(String),
}

#[derive(Clone, Copy)]
enum Entry {
    Bookmark,
    Element(usize),
    Marker,
}

const SPECIAL: &str = "address applet area article aside base basefont bgsound blockquote body br button caption center col colgroup dd details dir div dl dt embed fieldset figcaption figure footer form frame frameset h1 h2 h3 h4 h5 h6 head header hgroup hr html iframe img input li link listing main marquee menu meta nav noembed noframes noscript object ol p param plaintext pre script section select source style summary table tbody td template textarea tfoot th thead title tr track ul wbr xmp";
const SCOPE: &str = "applet caption html table td th marquee object template";
const IMPLIED: &str = "dd dt li menuitem optgroup option p rb rp rt rtc";
const THOROUGH: &str =
    "caption colgroup dd dt li optgroup option p rb rp rt rtc tbody td tfoot th thead tr";
const TABLE_ROWS: &str = "table tbody tfoot thead tr";
const TABLE_SECTIONS: &str = "tbody tfoot thead";
const TABLE_CELL_BREAK: &str = "caption col colgroup tbody td tfoot th thead tr";
const FORMATTING: &str = "b big code em font i s small strike strong tt u";
const BREAKOUT: &str = "b big blockquote body br center code dd div dl dt em embed h1 h2 h3 h4 h5 h6 head hr i img li listing menu meta nobr ol p pre ruby s small span strong strike sub sup table tt u ul var";
const BLOCKS: &str = "address article aside blockquote center details dialog dir div dl fieldset figcaption figure footer header hgroup main nav ol p section summary ul";
const CLOSERS: &str = "address article aside blockquote button center details dialog dir div dl fieldset figcaption figure footer header hgroup listing main menu nav ol pre section summary ul";
const HEAD_TAGS: &str = "base basefont bgsound link meta noframes script style template title";
const HEADINGS: &str = "h1 h2 h3 h4 h5 h6";
const MATH_TEXT: &str = "mi mo mn ms mtext";
const SVG_INT: &str = "foreignobject desc title";
const SELECT_TABLE: &str = "caption table tbody tfoot thead tr td th";
const VOID_TAGS: &str = "area br embed img keygen wbr input param source track hr";
const C1: [u32; 32] = [
    8364, 129, 8218, 402, 8222, 8230, 8224, 8225, 710, 8240, 352, 8249, 338, 141, 381, 143, 144,
    8216, 8217, 8220, 8221, 8226, 8211, 8212, 732, 8482, 353, 8250, 339, 157, 382, 376,
];

fn has(list: &str, name: &str) -> bool {
    list.split(' ').any(|t| t == name)
}

const fn whitespace(ch: char) -> bool {
    matches!(ch, '\t' | '\n' | '\x0C' | '\r' | ' ')
}

const fn is_ws(b: u8) -> bool {
    matches!(b, b'\t' | b'\n' | b'\x0C' | b' ')
}

fn read_ident(input: &str, at: &mut usize, stop_eq: bool) -> String {
    let (bytes, first, mut out) = (input.as_bytes(), *at, String::new());
    while *at < bytes.len()
        && !is_ws(bytes[*at])
        && !matches!(bytes[*at], b'/' | b'>')
        && (!stop_eq || *at == first || bytes[*at] != b'=')
    {
        let ch = input[*at..].chars().next().unwrap_or('\0');
        out.push(if ch == '\0' {
            '\u{FFFD}'
        } else {
            ch.to_ascii_lowercase()
        });
        *at += ch.len_utf8();
    }
    out
}

#[derive(Default)]
struct Parser<'a> {
    form: Option<usize>,
    formatting: Vec<Entry>,
    foster: bool,
    input: &'a str,
    mode: Mode,
    original: Mode,
    position: usize,
    skip_newline: bool,
    stack: Vec<usize>,
    state: State,
    templates: Vec<Mode>,
    text: String,
    tree: Tree,
    until: String,
}

pub(super) fn parse(html: &str) -> (Tree, usize) {
    let input = html.replace("\r\n", "\n").replace('\r', "\n");
    let mut tree = Tree::default();
    let mut mk = |name: &str| {
        tree.create(Data::Element {
            attributes: Vec::new(),
            name: name.into(),
            space: Space::Html,
        })
    };
    let (root, head, body) = (mk("html"), mk("head"), mk("body"));
    tree.attach(root, head, None);
    tree.attach(root, body, None);
    let mut p = Parser {
        input: &input,
        stack: vec![root, body],
        tree,
        ..Parser::default()
    };
    p.dispatch(Token::Start(
        "x-turndown".into(),
        vec![("id".into(), "turndown-root".into())],
        false,
    ));
    let wrapper = p.stack.last().copied().unwrap_or(body);
    p.run();
    (p.input, p.position) = ("</x-turndown>", 0);
    p.run();
    (p.tree, wrapper)
}

impl Parser<'_> {
    fn top(&self) -> usize {
        *self.stack.last().expect("non-empty stack")
    }

    fn flush(&mut self) {
        if self.text.is_empty() {
            return;
        }
        let mut text = std::mem::take(&mut self.text);
        if self.skip_newline {
            self.skip_newline = false;
            if text.starts_with('\n') {
                text.remove(0);
            }
            if text.is_empty() {
                return;
            }
        }
        self.dispatch(Token::Text(text));
    }

    fn emit(&mut self, token: Token) {
        self.flush();
        self.skip_newline = false;
        self.dispatch(token);
    }

    fn consume_ref(&mut self) {
        self.position += 1;
        let (t, u) = reference(&self.input[self.position..], false);
        self.text.push_str(&t);
        self.position += u;
    }

    fn run(&mut self) {
        while self.position < self.input.len() {
            let rest = &self.input[self.position..];
            if self.state == State::Plaintext {
                self.text.push_str(&rest.replace('\0', "\u{FFFD}"));
                self.position = self.input.len();
                break;
            }
            if self.state != State::Data {
                self.step_raw();
                continue;
            }
            let Some(at) = rest.find(['<', '&']) else {
                self.text.push_str(rest);
                self.position = self.input.len();
                break;
            };
            self.text.push_str(&rest[..at]);
            self.position += at;
            let b = self.input[self.position..].as_bytes();
            if b[0] == b'&' {
                self.consume_ref();
                continue;
            }
            match (b.get(1).copied(), b.get(2).copied()) {
                (Some(b'!'), _) => {
                    self.position += 2;
                    self.declaration();
                }
                (Some(b'/'), Some(c)) if c.is_ascii_alphabetic() => {
                    self.position += 2;
                    self.tag(true);
                }
                (Some(b'/'), Some(b'>')) => self.position += 3,
                (Some(b'/'), None) => {
                    self.text.push_str("</");
                    self.position += 2;
                }
                (Some(b'/'), Some(_)) => {
                    self.position += 2;
                    self.bogus();
                }
                (Some(c), _) if c.is_ascii_alphabetic() => {
                    self.position += 1;
                    self.tag(false);
                }
                (Some(b'?'), _) => {
                    self.position += 1;
                    self.bogus();
                }
                _ => {
                    self.text.push('<');
                    self.position += 1;
                }
            }
        }
        self.flush();
    }

    fn step_raw(&mut self) {
        let rest = &self.input[self.position..];
        let Some(at) = rest.find(['<', '&', '\0']) else {
            self.text.push_str(rest);
            self.position = self.input.len();
            return;
        };
        let (before, from) = rest.split_at(at);
        self.text.push_str(before);
        self.position += at;
        match from.as_bytes()[0] {
            b'\0' => {
                self.text.push('\u{FFFD}');
                self.position += 1;
            }
            b'&' if self.state == State::Rcdata => self.consume_ref(),
            b'&' => {
                self.text.push('&');
                self.position += 1;
            }
            _ => {
                let n = self.until.len();
                let ends = from[1..].strip_prefix('/').is_some_and(|t| {
                    t.len() > n
                        && t.as_bytes()[..n].eq_ignore_ascii_case(self.until.as_bytes())
                        && (is_ws(t.as_bytes()[n]) || matches!(t.as_bytes()[n], b'/' | b'>'))
                });
                if ends {
                    self.position += 2;
                    self.state = State::Data;
                    self.tag(true);
                } else {
                    self.text.push('<');
                    self.position += 1;
                }
            }
        }
    }

    fn bogus(&mut self) {
        let rest = &self.input[self.position..];
        self.position += rest.find('>').map_or(rest.len(), |e| e + 1);
        self.emit(Token::Comment);
    }

    fn declaration(&mut self) {
        let rest = &self.input[self.position..];
        if let Some(c) = rest.strip_prefix("--") {
            let skip = if c.starts_with('>') {
                1
            } else if c.starts_with("->") {
                2
            } else {
                [c.find("-->").map(|a| a + 3), c.find("--!>").map(|a| a + 4)]
                    .into_iter()
                    .flatten()
                    .min()
                    .unwrap_or(c.len())
            };
            self.position += 2 + skip;
            return self.emit(Token::Comment);
        }
        if rest.len() >= 7 && rest.as_bytes()[..7].eq_ignore_ascii_case(b"DOCTYPE") {
            self.position += rest.find('>').map_or(rest.len(), |e| e + 1);
            return self.flush();
        }
        if let Some(cdata) = rest.strip_prefix("[CDATA[")
            && self.stack.last().is_some_and(|&top| {
                !matches!(self.tree.element(top), Some((_, Space::Html)) | None)
            })
        {
            let end = cdata.find("]]>");
            self.text.push_str(&cdata[..end.unwrap_or(cdata.len())]);
            self.position += 7 + end.map_or(cdata.len(), |e| e + 3);
            return;
        }
        self.bogus();
    }

    fn tag(&mut self, end: bool) {
        let (bytes, mut at) = (self.input.as_bytes(), self.position);
        let skip = |at: &mut usize| {
            while *at < bytes.len() && is_ws(bytes[*at]) {
                *at += 1;
            }
        };
        let name = read_ident(self.input, &mut at, false);
        let (mut attrs, mut closing) = (Attrs::new(), false);
        loop {
            skip(&mut at);
            if at >= bytes.len() {
                self.position = at;
                return self.flush();
            }
            match bytes[at] {
                b'>' => {
                    at += 1;
                    break;
                }
                b'/' => {
                    at += 1;
                    if bytes.get(at) == Some(&b'>') {
                        closing = true;
                        at += 1;
                        break;
                    }
                    continue;
                }
                _ => {}
            }
            let key = read_ident(self.input, &mut at, true);
            skip(&mut at);
            let mut val = String::new();
            if bytes.get(at) == Some(&b'=') {
                at += 1;
                skip(&mut at);
                match bytes.get(at) {
                    Some(&q @ (b'"' | b'\'')) => {
                        at += 1;
                        let Some(len) = self.input[at..].find(q as char) else {
                            self.position = bytes.len();
                            return self.flush();
                        };
                        val = attribute_value(&self.input[at..at + len]);
                        at += len + 1;
                    }
                    Some(b'>') => {}
                    _ => {
                        let start = at;
                        while at < bytes.len() && !is_ws(bytes[at]) && bytes[at] != b'>' {
                            at += 1;
                        }
                        val = attribute_value(&self.input[start..at]);
                    }
                }
            }
            if !attrs.iter().any(|(k, _)| *k == key) {
                attrs.push((key, val));
            }
        }
        self.position = at;
        self.emit(if end {
            Token::End(name)
        } else {
            Token::Start(name, attrs, closing)
        });
    }

    fn dispatch(&mut self, token: Token) {
        let top = self.top();
        let Some((name, space)) = self.tree.element(top).filter(|(_, s)| *s != Space::Html) else {
            return self.mode_token(token);
        };
        let (tp, hp) = (self.tree.math_text(top), self.integration(top));
        let into = match &token {
            Token::Text(_) => tp || hp,
            Token::Start(tag, ..) => {
                (tp && tag != "mglyph" && tag != "malignmark")
                    || (tag == "svg" && space == Space::MathMl && name == "annotation-xml")
                    || hp
            }
            _ => false,
        };
        if into {
            self.mode_token(token)
        } else {
            self.foreign(token)
        }
    }

    fn integration(&self, node: usize) -> bool {
        match self.tree.element(node) {
            Some((n, Space::Svg)) => has(SVG_INT, n),
            Some(("annotation-xml", Space::MathMl)) => {
                self.tree.attribute(node, "encoding").is_some_and(|e| {
                    e.eq_ignore_ascii_case("text/html")
                        || e.eq_ignore_ascii_case("application/xhtml+xml")
                })
            }
            _ => false,
        }
    }

    fn foreign(&mut self, token: Token) {
        match token {
            Token::Text(t) => {
                let top = self.top();
                self.tree
                    .insert_text(top, &t.replace('\0', "\u{FFFD}"), None);
            }
            Token::Comment => {}
            Token::Start(name, attrs, closing) => {
                let breakout = has(BREAKOUT, &name)
                    || (name == "font"
                        && attrs
                            .iter()
                            .any(|(k, _)| matches!(k.as_str(), "color" | "face" | "size")));
                if breakout {
                    loop {
                        self.stack.pop();
                        let top = self.top();
                        if self.tree.html(top).is_some()
                            || self.tree.math_text(top)
                            || self.integration(top)
                        {
                            break;
                        }
                    }
                    return self.dispatch(Token::Start(name, attrs, closing));
                }
                let space = self
                    .tree
                    .element(self.top())
                    .map_or(Space::Html, |(_, s)| s);
                self.insert(&name, attrs, space);
                if closing {
                    self.stack.pop();
                }
            }
            Token::End(name) => {
                let mut i = self.stack.len() - 1;
                loop {
                    if self
                        .tree
                        .element(self.stack[i])
                        .is_some_and(|(l, _)| l.eq_ignore_ascii_case(&name))
                    {
                        return self.stack.truncate(i);
                    }
                    if i == 0 {
                        return;
                    }
                    i -= 1;
                    if self.tree.html(self.stack[i]).is_some() {
                        return self.mode_token(Token::End(name));
                    }
                }
            }
        }
    }

    fn target(&mut self) -> (usize, Option<usize>) {
        let top = self.top();
        if self.foster && self.tree.is_in(top, TABLE_ROWS) {
            let table = self.stack.iter().rposition(|&n| self.tree.is(n, "table"));
            let tpl = self
                .stack
                .iter()
                .rposition(|&n| self.tree.is(n, "template"));
            let (parent, before) = match (table, tpl) {
                (t, Some(p)) if t.is_none_or(|t| p > t) => (self.stack[p], None),
                (Some(t), _) => match self.tree.nodes[self.stack[t]].parent {
                    Some(p) => (p, Some(self.stack[t])),
                    None => (self.stack[t - 1], None),
                },
                _ => (self.stack[0], None),
            };
            return (self.content(parent), before);
        }
        (self.content(top), None)
    }

    fn content(&mut self, node: usize) -> usize {
        if !self.tree.is(node, "template") {
            return node;
        }
        if let Some(c) = self.tree.nodes[node].content {
            return c;
        }
        let c = self.tree.create(Data::Comment);
        self.tree.nodes[node].content = Some(c);
        c
    }

    fn insert(&mut self, name: &str, attributes: Attrs, space: Space) -> usize {
        let node = self.tree.create(Data::Element {
            attributes,
            name: name.to_owned(),
            space,
        });
        let (p, b) = self.target();
        self.tree.attach(p, node, b);
        self.stack.push(node);
        node
    }

    fn html(&mut self, name: &str, attrs: Attrs) -> usize {
        self.insert(name, attrs, Space::Html)
    }

    fn raw_element(&mut self, name: &str, attrs: Attrs, state: State) {
        self.html(name, attrs);
        (self.state, self.until, self.original, self.mode) =
            (state, name.to_owned(), self.mode, Mode::Text);
    }

    fn scan_stack(&self, hit: impl Fn(usize) -> bool, stop: impl Fn(usize) -> bool) -> bool {
        for &n in self.stack.iter().rev() {
            if hit(n) {
                return true;
            }
            if stop(n) {
                return false;
            }
        }
        false
    }

    fn scoped(&self, hit: impl Fn(usize) -> bool, extra: &[&str]) -> bool {
        self.scan_stack(hit, |n| match self.tree.element(n) {
            Some((t, Space::Html)) => has(SCOPE, t) || extra.contains(&t),
            Some((t, Space::MathMl)) => has(MATH_TEXT, t) || t == "annotation-xml",
            Some((t, Space::Svg)) => has(SVG_INT, t),
            None => false,
        })
    }

    fn in_scope(&self, name: &str) -> bool {
        self.scoped(|n| self.tree.is(n, name), &[])
    }

    fn in_table_scope(&self, name: &str) -> bool {
        self.scan_stack(
            |n| self.tree.is(n, name),
            |n| self.tree.is_in(n, "html table template"),
        )
    }

    fn contains(&self, name: &str) -> bool {
        self.stack.iter().any(|&n| self.tree.is(n, name))
    }

    fn implied(&mut self, except: Option<&str>, thorough: bool) {
        let list = if thorough { THOROUGH } else { IMPLIED };
        while let Some(&top) = self.stack.last() {
            let name = self.tree.html(top);
            if (except.is_some() && name == except) || !name.is_some_and(|n| has(list, n)) {
                break;
            }
            self.stack.pop();
        }
    }

    fn pop_until(&mut self, pred: impl Fn(&Tree, usize) -> bool) {
        let mut i = self.stack.len() - 1;
        while i > 0 && !pred(&self.tree, self.stack[i]) {
            i -= 1;
        }
        self.stack.truncate(i);
    }

    fn pop_tag(&mut self, name: &str) {
        self.pop_until(|t, n| t.is(n, name));
    }

    fn remove_element(&mut self, node: usize) {
        if let Some(i) = self.stack.iter().rposition(|&o| o == node) {
            self.stack.remove(i);
        }
    }

    fn clear_to(&mut self, context: &str) {
        let mut i = self.stack.len() - 1;
        while i > 0 && !self.tree.is_in(self.stack[i], context) {
            i -= 1;
        }
        self.stack.truncate(i + 1);
    }

    fn close_block(&mut self, tag: &str, mode: Mode) -> bool {
        if !self.in_table_scope(tag) {
            return false;
        }
        self.implied(None, false);
        self.pop_tag(tag);
        self.clear_to_marker();
        self.mode = mode;
        true
    }

    fn close_p(&mut self) {
        if self.scoped(|n| self.tree.is(n, "p"), &["button"]) {
            self.body_end("p".into());
        }
    }

    fn clear_to_marker(&mut self) {
        let i = self
            .formatting
            .iter()
            .rposition(|e| matches!(e, Entry::Marker))
            .unwrap_or(0);
        self.formatting.truncate(i);
    }

    fn find_formatting(&self, name: &str) -> Option<usize> {
        for (i, &entry) in self.formatting.iter().enumerate().rev() {
            match entry {
                Entry::Marker => return None,
                Entry::Element(n) if self.tree.is(n, name) => return Some(i),
                _ => {}
            }
        }
        None
    }

    fn formatting_index(&self, node: usize) -> Option<usize> {
        self.formatting
            .iter()
            .position(|&e| matches!(e, Entry::Element(o) if o == node))
    }

    fn push_formatting(&mut self, node: usize) {
        let Data::Element {
            attributes: target,
            name: target_name,
            ..
        } = &self.tree.nodes[node].data
        else {
            return;
        };
        let mut same = 0;
        for i in (0..self.formatting.len()).rev() {
            let Entry::Element(open) = self.formatting[i] else {
                if matches!(self.formatting[i], Entry::Marker) {
                    break;
                }
                continue;
            };
            let equal = matches!(
                &self.tree.nodes[open].data,
                Data::Element { name, attributes, space: Space::Html }
                    if name == target_name
                        && attributes.len() == target.len()
                        && target.iter().all(|a| attributes.contains(a))
            );
            if equal {
                same += 1;
                if same == 3 {
                    self.formatting.remove(i);
                    break;
                }
            }
        }
        self.formatting.push(Entry::Element(node));
    }

    fn recreate(&mut self, index: usize) -> usize {
        let Entry::Element(node) = self.formatting[index] else {
            return 0;
        };
        let Data::Element {
            name, attributes, ..
        } = &self.tree.nodes[node].data
        else {
            return 0;
        };
        let (name, attributes) = (name.clone(), attributes.clone());
        self.tree.create(Data::Element {
            attributes,
            name,
            space: Space::Html,
        })
    }

    fn reconstruct(&mut self) {
        let stop = |e: &Entry| match *e {
            Entry::Marker => true,
            Entry::Element(n) => self.stack.contains(&n),
            Entry::Bookmark => false,
        };
        if self.formatting.last().is_none_or(stop) {
            return;
        }
        let start = self.formatting.iter().rposition(stop).map_or(0, |i| i + 1);
        for at in start..self.formatting.len() {
            let created = self.recreate(at);
            let (p, b) = self.target();
            self.tree.attach(p, created, b);
            self.stack.push(created);
            self.formatting[at] = Entry::Element(created);
        }
    }

    fn adoption(&mut self, name: &str) -> bool {
        let top = self.top();
        if self.tree.is(top, name) && self.formatting_index(top).is_none() {
            self.stack.pop();
            return true;
        }
        for _ in 0..8 {
            let Some(entry) = self.find_formatting(name) else {
                return false;
            };
            let Entry::Element(formatting) = self.formatting[entry] else {
                return false;
            };
            let Some(pos) = self.stack.iter().rposition(|&n| n == formatting) else {
                self.formatting.remove(entry);
                return true;
            };
            if !self.scoped(|n| n == formatting, &[]) {
                return true;
            }
            let furthest = (pos + 1..self.stack.len()).find(|&i| {
                let n = self.stack[i];
                self.tree.is_in(n, SPECIAL)
                    || matches!(self.tree.element(n), Some((t, Space::MathMl)) if has(MATH_TEXT, t) || t == "annotation-xml")
                    || matches!(self.tree.element(n), Some((t, Space::Svg)) if has(SVG_INT, t))
            });
            let Some(mut idx) = furthest else {
                self.pop_until(|_, n| n == formatting);
                self.formatting.remove(entry);
                return true;
            };
            let (block, common) = (self.stack[idx], self.stack[pos - 1]);
            self.formatting.insert(entry + 1, Entry::Bookmark);
            let (mut last, mut count) = (block, 0);
            loop {
                count += 1;
                idx -= 1;
                let node = self.stack[idx];
                if node == formatting {
                    break;
                }
                let mut at = self.formatting_index(node);
                if count > 3
                    && let Some(found) = at
                {
                    self.formatting.remove(found);
                    at = None;
                }
                let Some(found) = at else {
                    self.remove_element(node);
                    continue;
                };
                let created = self.recreate(found);
                self.formatting[found] = Entry::Element(created);
                self.stack[idx] = created;
                if last == block {
                    if let Some(bm) = self
                        .formatting
                        .iter()
                        .position(|e| matches!(e, Entry::Bookmark))
                    {
                        self.formatting.remove(bm);
                    }
                    let after = self
                        .formatting_index(created)
                        .map_or(self.formatting.len(), |a| a + 1);
                    self.formatting.insert(after, Entry::Bookmark);
                }
                self.tree.attach(created, last, None);
                last = created;
            }
            if self.foster && self.tree.is_in(common, TABLE_ROWS) {
                self.tree.detach(last);
                let saved = self.stack.clone();
                self.stack.push(common);
                let (parent, before) = self.target();
                self.stack = saved;
                self.tree.attach(parent, last, before);
            } else {
                let parent = self.content(common);
                self.tree.attach(parent, last, None);
            }
            let Some(entry) = self.formatting_index(formatting) else {
                return true;
            };
            let created = self.recreate(entry);
            for child in std::mem::take(&mut self.tree.nodes[block].children) {
                self.tree.nodes[child].parent = Some(created);
                self.tree.nodes[created].children.push(child);
            }
            self.tree.attach(block, created, None);
            self.formatting.remove(entry);
            if let Some(bm) = self
                .formatting
                .iter()
                .position(|e| matches!(e, Entry::Bookmark))
            {
                self.formatting[bm] = Entry::Element(created);
            }
            self.remove_element(formatting);
            let at = self
                .stack
                .iter()
                .rposition(|&n| n == block)
                .map_or(self.stack.len(), |a| a + 1);
            self.stack.insert(at, created);
        }
        true
    }

    fn reset(&mut self) {
        for i in (0..self.stack.len()).rev() {
            let last = i == 0;
            if let Some(name) = self.tree.html(self.stack[i]) {
                self.mode = match name {
                    "select" => {
                        let in_table = self.stack[..i]
                            .iter()
                            .rev()
                            .take_while(|&&o| !self.tree.is(o, "template"))
                            .any(|&o| self.tree.is(o, "table"));
                        if in_table {
                            Mode::SelectInTable
                        } else {
                            Mode::Select
                        }
                    }
                    "tr" => Mode::Row,
                    "tbody" | "tfoot" | "thead" => Mode::TableBody,
                    "caption" => Mode::Caption,
                    "colgroup" => Mode::ColumnGroup,
                    "table" => Mode::Table,
                    "template" => self.templates.last().copied().unwrap_or(Mode::Body),
                    "body" | "html" => Mode::Body,
                    "td" | "th" if !last => Mode::Cell,
                    _ if last => Mode::Body,
                    _ => continue,
                };
                return;
            }
            if last {
                self.mode = Mode::Body;
                return;
            }
        }
    }

    fn head(&mut self, token: Token) {
        match token {
            Token::Start(name, attrs, _) => match name.as_str() {
                "meta" | "base" | "basefont" | "bgsound" | "link" => {
                    self.html(&name, attrs);
                    self.stack.pop();
                }
                "title" => self.raw_element(&name, attrs, State::Rcdata),
                "noscript" | "noframes" | "style" | "script" => {
                    self.raw_element(&name, attrs, State::RawText);
                }
                "template" => {
                    self.html(&name, attrs);
                    self.formatting.push(Entry::Marker);
                    self.mode = Mode::Template;
                    self.templates.push(Mode::Template);
                }
                _ => {}
            },
            Token::End(name) if name == "template" && self.contains("template") => {
                self.implied(None, true);
                self.pop_tag("template");
                self.clear_to_marker();
                self.templates.pop();
                self.reset();
            }
            _ => {}
        }
    }

    fn mode_token(&mut self, token: Token) {
        if self.mode == Mode::Text {
            match token {
                Token::Text(t) => {
                    let top = self.top();
                    self.tree.insert_text(top, &t, None);
                }
                Token::End(_) => {
                    self.stack.pop();
                    self.mode = self.original;
                }
                _ => {}
            }
            return;
        }
        if matches!(token, Token::Comment) {
            let node = self.tree.create(Data::Comment);
            let (p, b) = self.target();
            return self.tree.attach(p, node, b);
        }
        match self.mode {
            Mode::Body => self.body(token),
            Mode::Caption | Mode::Cell => self.caption_or_cell(token),
            Mode::ColumnGroup => self.column_group(token),
            Mode::Table => self.table(token),
            Mode::TableBody | Mode::Row => self.table_section(token),
            Mode::Select | Mode::SelectInTable => self.select(token),
            Mode::Template => self.template(token),
            Mode::Text => unreachable!(),
        }
    }

    fn caption_or_cell(&mut self, token: Token) {
        let is_cap = self.mode == Mode::Caption;
        let (close_mode, ignored) = if is_cap {
            (
                Mode::Table,
                "body col colgroup html tbody td tfoot th thead tr",
            )
        } else {
            (Mode::Row, "body caption col colgroup html")
        };
        let active = if is_cap {
            "caption"
        } else if self.in_table_scope("td") {
            "td"
        } else {
            "th"
        };
        match &token {
            Token::Start(n, ..) if has(TABLE_CELL_BREAK, n) => {
                if self.close_block(active, close_mode) {
                    self.mode_token(token);
                }
            }
            Token::End(n)
                if (is_cap && n == "caption") || (!is_cap && matches!(n.as_str(), "td" | "th")) =>
            {
                self.close_block(n, close_mode);
            }
            Token::End(n) if (is_cap && n == "table") || (!is_cap && has(TABLE_ROWS, n)) => {
                if self.in_table_scope(if is_cap { "caption" } else { n })
                    && self.close_block(active, close_mode)
                {
                    self.mode_token(token);
                }
            }
            Token::End(n) if has(ignored, n) => {}
            _ => self.body(token),
        }
    }

    fn column_group(&mut self, token: Token) {
        let leave = |p: &mut Self, tok: Option<Token>| {
            if p.tree.is(p.top(), "colgroup") {
                p.stack.pop();
                p.mode = Mode::Table;
                if let Some(t) = tok {
                    p.mode_token(t);
                }
            }
        };
        match token {
            Token::Text(t) => {
                let rest = t.trim_start_matches(whitespace);
                let lead = &t[..t.len() - rest.len()];
                if !lead.is_empty() {
                    let (p, b) = self.target();
                    self.tree.insert_text(p, lead, b);
                }
                if !rest.is_empty() {
                    leave(self, Some(Token::Text(rest.to_owned())));
                }
            }
            Token::Start(ref n, ..) if n == "html" => self.body(token),
            Token::Start(n, attrs, _) if n == "col" => {
                self.html(&n, attrs);
                self.stack.pop();
            }
            Token::Start(ref n, ..) | Token::End(ref n) if n == "template" => self.head(token),
            Token::End(ref n) if n == "colgroup" => leave(self, None),
            Token::End(ref n) if n == "col" => {}
            token => leave(self, Some(token)),
        }
    }

    fn table_section(&mut self, token: Token) {
        let is_row = self.mode == Mode::Row;
        let (ctx, parent_mode) = if is_row {
            ("tr template html", Mode::TableBody)
        } else {
            ("tbody tfoot thead template html", Mode::Table)
        };
        let in_self = |p: &Self| {
            if is_row {
                p.in_table_scope("tr")
            } else {
                ["tbody", "thead", "tfoot"]
                    .into_iter()
                    .any(|t| p.in_table_scope(t))
            }
        };
        let pop = |p: &mut Self, tok: Option<Token>| {
            p.clear_to(ctx);
            p.stack.pop();
            p.mode = parent_mode;
            if let Some(t) = tok {
                p.mode_token(t);
            }
        };
        match token {
            Token::Start(n, attrs, _) if !is_row && n == "tr" => {
                self.clear_to(ctx);
                self.html(&n, attrs);
                self.mode = Mode::Row;
            }
            Token::Start(n, attrs, _) if is_row && matches!(n.as_str(), "th" | "td") => {
                self.clear_to(ctx);
                self.html(&n, attrs);
                self.mode = Mode::Cell;
                self.formatting.push(Entry::Marker);
            }
            Token::Start(ref n, ..) if !is_row && matches!(n.as_str(), "th" | "td") => {
                self.mode_token(Token::Start("tr".into(), Vec::new(), false));
                self.mode_token(token);
            }
            Token::Start(ref n, ..)
                if has(
                    if is_row {
                        "caption col colgroup tbody tfoot thead tr"
                    } else {
                        "caption col colgroup tbody tfoot thead"
                    },
                    n,
                ) =>
            {
                if in_self(self) {
                    pop(self, Some(token));
                }
            }
            Token::End(ref n) if n == "table" => {
                if in_self(self) {
                    pop(self, Some(token));
                }
            }
            Token::End(ref n) if is_row && n == "tr" => {
                if in_self(self) {
                    pop(self, None);
                }
            }
            Token::End(ref n) if has(TABLE_SECTIONS, n) => {
                if self.in_table_scope(n) && (!is_row || in_self(self)) {
                    pop(self, is_row.then_some(token));
                }
            }
            Token::End(ref n)
                if has(
                    if is_row {
                        "body caption col colgroup html td th"
                    } else {
                        "body caption col colgroup html td th tr"
                    },
                    n,
                ) => {}
            token => self.table(token),
        }
    }

    fn template(&mut self, token: Token) {
        match token {
            Token::Text(_) => self.body(token),
            Token::Start(ref n, ..) if has(HEAD_TAGS, n) => self.head(token),
            Token::Start(ref n, ..) => {
                let mode = match n.as_str() {
                    "caption" | "colgroup" | "tbody" | "tfoot" | "thead" => Mode::Table,
                    "col" => Mode::ColumnGroup,
                    "tr" => Mode::TableBody,
                    "td" | "th" => Mode::Row,
                    _ => Mode::Body,
                };
                self.mode = mode;
                if let Some(last) = self.templates.last_mut() {
                    *last = mode;
                }
                self.mode_token(token);
            }
            Token::End(ref n) if n == "template" => self.head(token),
            _ => {}
        }
    }

    fn body(&mut self, token: Token) {
        match token {
            Token::Text(t) => {
                let t = t.replace('\0', "");
                if !t.is_empty() {
                    self.reconstruct();
                    let (p, b) = self.target();
                    self.tree.insert_text(p, &t, b);
                }
            }
            Token::Comment => {}
            Token::Start(name, attrs, closing) => self.body_start(name, attrs, closing),
            Token::End(name) => self.body_end(name),
        }
    }

    fn body_start(&mut self, name: String, attrs: Attrs, closing: bool) {
        match name.as_str() {
            t if has("html body frameset frame head", t) || has(TABLE_CELL_BREAK, t) => {}
            t if has(HEAD_TAGS, t) => self.head(Token::Start(name, attrs, closing)),
            t if has(BLOCKS, t)
                || has(HEADINGS, t)
                || matches!(t, "menu" | "pre" | "listing" | "plaintext") =>
            {
                self.close_p();
                if (t == "menu" && self.tree.is(self.top(), "menuitem"))
                    || (has(HEADINGS, t) && self.tree.is_in(self.top(), HEADINGS))
                {
                    self.stack.pop();
                }
                self.html(&name, attrs);
                if t == "plaintext" {
                    self.state = State::Plaintext;
                } else if matches!(t, "pre" | "listing") {
                    self.skip_newline = true;
                }
            }
            "form" => {
                if self.form.is_some() && !self.contains("template") {
                    return;
                }
                self.close_p();
                let node = self.html(&name, attrs);
                if !self.contains("template") {
                    self.form = Some(node);
                }
            }
            "li" | "dd" | "dt" => {
                for &node in self.stack.iter().rev() {
                    let tag = self.tree.html(node);
                    let hit = if name == "li" {
                        tag == Some("li")
                    } else {
                        matches!(tag, Some("dd" | "dt"))
                    };
                    if hit {
                        self.body_end(tag.unwrap_or_default().to_owned());
                        break;
                    }
                    let special = tag.is_some_and(|t| has(SPECIAL, t))
                        || (tag.is_none() && self.integration(node));
                    if special && !matches!(tag, Some("address" | "div" | "p")) {
                        break;
                    }
                }
                self.close_p();
                self.html(&name, attrs);
            }
            "button" if self.in_scope("button") => {
                self.body_end("button".into());
                self.mode_token(Token::Start(name, attrs, closing));
            }
            t if t == "a" || t == "nobr" || has(FORMATTING, t) => {
                if t == "a"
                    && let Some(e) = self.find_formatting("a")
                    && let Entry::Element(n) = self.formatting[e]
                {
                    self.body_end("a".into());
                    if let Some(i) = self.formatting_index(n) {
                        self.formatting.remove(i);
                    }
                    self.remove_element(n);
                }
                self.reconstruct();
                if t == "nobr" && self.in_scope("nobr") {
                    self.body_end("nobr".into());
                    self.reconstruct();
                }
                let node = self.html(&name, attrs);
                self.push_formatting(node);
            }
            "applet" | "marquee" | "object" => {
                self.reconstruct();
                self.html(&name, attrs);
                self.formatting.push(Entry::Marker);
            }
            "table" => {
                self.html(&name, attrs);
                self.mode = Mode::Table;
            }
            t if has(VOID_TAGS, t) => {
                if t == "hr" {
                    self.close_p();
                    if self.tree.is(self.top(), "menuitem") {
                        self.stack.pop();
                    }
                } else if !matches!(t, "param" | "source" | "track") {
                    self.reconstruct();
                }
                self.html(&name, attrs);
                self.stack.pop();
            }
            "image" => self.body_start("img".into(), attrs, closing),
            "textarea" | "xmp" | "iframe" | "noembed" | "noscript" => {
                if name == "xmp" {
                    self.close_p();
                    self.reconstruct();
                }
                let st = if name == "textarea" {
                    State::Rcdata
                } else {
                    State::RawText
                };
                self.raw_element(&name, attrs, st);
                if name == "textarea" {
                    self.skip_newline = true;
                }
            }
            "select" => {
                self.reconstruct();
                self.html(&name, attrs);
                self.mode = if matches!(
                    self.mode,
                    Mode::Table | Mode::Caption | Mode::TableBody | Mode::Row | Mode::Cell
                ) {
                    Mode::SelectInTable
                } else {
                    Mode::Select
                };
            }
            "optgroup" | "option" | "menuitem" => {
                if name == "menuitem" && self.tree.is(self.top(), "menuitem") {
                    self.stack.pop();
                } else if name != "menuitem" && self.tree.is(self.top(), "option") {
                    self.body_end("option".into());
                }
                self.reconstruct();
                self.html(&name, attrs);
            }
            "rb" | "rtc" | "rp" | "rt" => {
                if self.in_scope("ruby") {
                    self.implied(matches!(name.as_str(), "rp" | "rt").then_some("rtc"), false);
                }
                self.html(&name, attrs);
            }
            "math" | "svg" => {
                self.reconstruct();
                self.insert(
                    &name,
                    attrs,
                    if name == "math" {
                        Space::MathMl
                    } else {
                        Space::Svg
                    },
                );
                if closing {
                    self.stack.pop();
                }
            }
            _ => {
                self.reconstruct();
                self.html(&name, attrs);
            }
        }
    }

    fn body_end(&mut self, name: String) {
        let close_scoped =
            |p: &mut Self, tag: &str, except: Option<&str>, extra: &[&str], clear: bool| {
                if p.scoped(|n| p.tree.is(n, tag), extra) {
                    p.implied(except, false);
                    p.pop_tag(tag);
                    if clear {
                        p.clear_to_marker();
                    }
                }
            };
        match name.as_str() {
            "template" => self.head(Token::End(name)),
            "body" | "html" => {}
            t if has(CLOSERS, t) => close_scoped(self, t, None, &[], false),
            "form" => {
                if !self.contains("template") {
                    if let Some(f) = self.form.take().filter(|&f| self.scoped(|n| n == f, &[])) {
                        self.implied(None, false);
                        self.remove_element(f);
                    }
                } else {
                    close_scoped(self, "form", None, &[], false);
                }
            }
            "p" => {
                if !self.scoped(|n| self.tree.is(n, "p"), &["button"]) {
                    self.body_start("p".into(), Vec::new(), false);
                    self.mode_token(Token::End(name));
                } else {
                    self.implied(Some("p"), false);
                    self.pop_tag("p");
                }
            }
            "li" => close_scoped(self, "li", Some("li"), &["ol", "ul"], false),
            "dd" | "dt" => close_scoped(self, &name, Some(&name), &[], false),
            t if has(HEADINGS, t) => {
                if self.scoped(|n| self.tree.is_in(n, HEADINGS), &[]) {
                    self.implied(None, false);
                    self.pop_until(|tree, n| tree.is_in(n, HEADINGS));
                }
            }
            t if (t == "a" || t == "nobr" || has(FORMATTING, t)) && self.adoption(t) => {}
            "applet" | "marquee" | "object" => close_scoped(self, &name, None, &[], true),
            "br" => self.body_start("br".into(), Vec::new(), false),
            _ => {
                for &node in self.stack.iter().rev() {
                    if self.tree.is(node, &name) {
                        self.implied(Some(&name), false);
                        return self.pop_until(|_, n| n == node);
                    }
                    let tag = self.tree.html(node);
                    if tag.is_some_and(|t| has(SPECIAL, t))
                        || (tag.is_none() && self.integration(node))
                        || self.tree.math_text(node)
                    {
                        return;
                    }
                }
            }
        }
    }

    fn table(&mut self, token: Token) {
        let foster = |p: &mut Self, tok: Token| {
            p.foster = true;
            p.body(tok);
            p.foster = false;
        };
        match token {
            Token::Text(t) => {
                if !self.tree.is_in(self.top(), TABLE_ROWS) {
                    return foster(self, Token::Text(t));
                }
                let t = t.replace('\0', "");
                if t.is_empty() {
                    return;
                }
                if t.chars().any(|c| !whitespace(c)) {
                    foster(self, Token::Text(t));
                } else {
                    let top = self.top();
                    self.tree.insert_text(top, &t, None);
                }
            }
            Token::Comment => {}
            Token::Start(name, attrs, closing) => match name.as_str() {
                "caption" | "colgroup" | "tbody" | "tfoot" | "thead" => {
                    self.clear_to("table template html");
                    if name == "caption" {
                        self.formatting.push(Entry::Marker);
                    }
                    self.html(&name, attrs);
                    self.mode = match name.as_str() {
                        "caption" => Mode::Caption,
                        "colgroup" => Mode::ColumnGroup,
                        _ => Mode::TableBody,
                    };
                }
                "col" | "td" | "th" | "tr" => {
                    let wrap = if name == "col" { "colgroup" } else { "tbody" };
                    self.table(Token::Start(wrap.into(), Vec::new(), false));
                    self.mode_token(Token::Start(name, attrs, closing));
                }
                "table" => {
                    if self.in_table_scope("table") {
                        self.table(Token::End("table".into()));
                        self.mode_token(Token::Start(name, attrs, closing));
                    }
                }
                "style" | "script" | "template" => self.head(Token::Start(name, attrs, closing)),
                "input"
                    if attrs
                        .iter()
                        .find(|(k, _)| k == "type")
                        .is_some_and(|(_, v)| v.eq_ignore_ascii_case("hidden")) =>
                {
                    self.html(&name, attrs);
                    self.stack.pop();
                }
                "form" => {
                    if self.form.is_none() && !self.contains("template") {
                        let node = self.html(&name, attrs);
                        self.form = Some(node);
                        self.pop_until(|_, n| n == node);
                    }
                }
                _ => foster(self, Token::Start(name, attrs, closing)),
            },
            Token::End(name) => match name.as_str() {
                "table" => {
                    if self.in_table_scope("table") {
                        self.pop_tag("table");
                        self.reset();
                    }
                }
                "body" | "html" => {}
                t if has(TABLE_CELL_BREAK, t) => {}
                "template" => self.head(Token::End(name)),
                _ => foster(self, Token::End(name)),
            },
        }
    }

    fn select(&mut self, token: Token) {
        if self.mode == Mode::SelectInTable {
            match &token {
                Token::Start(n, ..) if has(SELECT_TABLE, n) => {
                    self.mode = Mode::Select;
                    self.select(Token::End("select".into()));
                    return self.mode_token(token);
                }
                Token::End(n) if has(SELECT_TABLE, n) => {
                    if self.in_table_scope(n) {
                        self.mode = Mode::Select;
                        self.select(Token::End("select".into()));
                        self.mode_token(token);
                    }
                    return;
                }
                _ => {}
            }
        }
        let in_select = |p: &Self| {
            p.scan_stack(
                |n| p.tree.is(n, "select"),
                |n| !p.tree.is_in(n, "optgroup option"),
            )
        };
        match token {
            Token::Text(t) => {
                let t = t.replace('\0', "");
                if !t.is_empty() {
                    let (p, b) = self.target();
                    self.tree.insert_text(p, &t, b);
                }
            }
            Token::Comment => {}
            Token::Start(ref n, ..) if n == "html" => self.body(token),
            Token::Start(n, attrs, _) if matches!(n.as_str(), "option" | "optgroup") => {
                if self.tree.is(self.top(), "option") {
                    self.select(Token::End("option".into()));
                }
                if n == "optgroup" && self.tree.is(self.top(), "optgroup") {
                    self.select(Token::End("optgroup".into()));
                }
                self.html(&n, attrs);
            }
            Token::Start(n, ..) if n == "select" => self.select(Token::End(n)),
            Token::Start(ref n, ..) if matches!(n.as_str(), "input" | "keygen" | "textarea") => {
                if in_select(self) {
                    self.select(Token::End("select".into()));
                    self.mode_token(token);
                }
            }
            Token::Start(ref n, ..) if matches!(n.as_str(), "script" | "template") => {
                self.head(token)
            }
            Token::End(ref n) if n == "optgroup" => {
                let len = self.stack.len();
                if self.tree.is(self.top(), "option")
                    && len > 1
                    && self.tree.is(self.stack[len - 2], "optgroup")
                {
                    self.select(Token::End("option".into()));
                }
                if self.tree.is(self.top(), "optgroup") {
                    self.stack.pop();
                }
            }
            Token::End(ref n) if n == "option" => {
                if self.tree.is(self.top(), "option") {
                    self.stack.pop();
                }
            }
            Token::End(ref n) if n == "select" => {
                if in_select(self) {
                    self.pop_tag("select");
                    self.reset();
                }
            }
            Token::End(ref n) if n == "template" => self.head(token),
            _ => {}
        }
    }
}

fn attribute_value(raw: &str) -> String {
    let (mut out, mut rest) = (String::new(), raw);
    while let Some(at) = rest.find(['&', '\0']) {
        out.push_str(&rest[..at]);
        if rest.as_bytes()[at] == b'\0' {
            out.push('\u{FFFD}');
            rest = &rest[at + 1..];
            continue;
        }
        let (text, used) = reference(&rest[at + 1..], true);
        out.push_str(&text);
        rest = &rest[at + 1 + used..];
    }
    out.push_str(rest);
    out
}

fn reference(rest: &str, attribute: bool) -> (String, usize) {
    let bytes = rest.as_bytes();
    match bytes.first() {
        None | Some(b'\t' | b'\n' | b'\x0C' | b' ' | b'<' | b'&') => ("&".into(), 0),
        Some(b'#') => {
            let hex = matches!(bytes.get(1), Some(b'x' | b'X'));
            let start = usize::from(hex) + 1;
            let digits = bytes[start..]
                .iter()
                .take_while(|b| {
                    if hex {
                        b.is_ascii_hexdigit()
                    } else {
                        b.is_ascii_digit()
                    }
                })
                .count();
            if digits == 0 {
                return ("&".into(), 0);
            }
            let val = u32::from_str_radix(&rest[start..start + digits], if hex { 16 } else { 10 })
                .unwrap_or(u32::MAX);
            let used = start + digits + usize::from(bytes.get(start + digits) == Some(&b';'));
            let ch = match val {
                0 => '\u{FFFD}',
                0x80..=0x9F => char::from_u32(C1[(val - 0x80) as usize]).unwrap_or('\u{FFFD}'),
                _ => char::from_u32(val).unwrap_or('\u{FFFD}'),
            };
            (ch.to_string(), used)
        }
        Some(_) => {
            let found = (1..=rest.len().min(32)).rev().find_map(|len| {
                rest.is_char_boundary(len)
                    .then(|| entities::lookup(&rest[..len]).map(|v| (len, v)))
                    .flatten()
            });
            let Some((len, val)) = found else {
                return ("&".into(), 0);
            };
            if attribute
                && !rest[..len].ends_with(';')
                && bytes
                    .get(len)
                    .is_some_and(|b| *b == b'=' || b.is_ascii_alphanumeric())
            {
                return (format!("&{}", &rest[..len]), len);
            }
            (val.to_owned(), len)
        }
    }
}
