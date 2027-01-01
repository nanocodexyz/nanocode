use std::cmp::{max, min};
use std::collections::{HashMap, HashSet, VecDeque};
use std::iter::FusedIterator;
use std::ops::{Index, IndexMut, Range};

use super::first_pass::run_first_pass;
use super::scan::*;
use super::{Alignment, CodeBlockKind, CowStr, Event, LinkType, Options, Tag, TagEnd};

pub(super) const LINK_DESTINATION_PARENTHESES_MAX: usize = 32;
const LINK_REFERENCE_EXPANSION_BYTES_MIN: usize = 100_000;

#[derive(Debug, Default, Clone, Copy)]
pub(super) struct Item {
    pub start: usize,
    pub end: usize,
    pub body: ItemBody,
}

impl Item {
    pub(super) const fn new(start: usize, end: usize, body: ItemBody) -> Self {
        Self { start, end, body }
    }
}

#[derive(Debug, PartialEq, Clone, Copy, Default)]
pub(super) enum ItemBody {
    MaybeEmphasis(usize, bool, bool),
    MaybeSmartQuote(u8, bool, bool),
    MaybeCode(usize, bool),
    MaybeHtml,
    MaybeLinkOpen(bool),
    MaybeLinkClose(bool),
    Tag(TagEnd),
    Code(usize),
    Link(usize, bool),
    FootnoteReference(usize),
    TaskListMarker(bool),
    InlineHtml(Option<usize>),
    SynthesizeText(usize),
    SynthesizeChar(char),
    Html,
    Text,
    SoftBreak,
    HardBreak(bool),
    #[default]
    Root,
    TightParagraph,
    Rule,
    CodeBlock(Option<usize>),
    List(bool, u8, u64),
    ListItem(usize),
    FootnoteDefinition(usize),
    Table(usize),
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Node {
    pub child: Option<usize>,
    pub next: Option<usize>,
    pub item: Item,
}

#[derive(Clone)]
pub(super) struct Tree {
    nodes: Vec<Node>,
    pub(super) spine: Vec<usize>,
    pub(super) current: Option<usize>,
}

impl Tree {
    pub(super) fn with_capacity(capacity: usize) -> Self {
        let mut nodes = Vec::with_capacity(capacity);
        nodes.push(Node {
            child: None,
            next: None,
            item: Item::default(),
        });
        Self {
            nodes,
            spine: Vec::new(),
            current: None,
        }
    }

    pub(super) fn append(&mut self, item: Item) -> usize {
        self.nodes.push(Node {
            child: None,
            next: None,
            item,
        });
        let pos = self.nodes.len() - 1;
        if let Some(cur) = self.current {
            self[cur].next = Some(pos);
        } else if let Some(&parent) = self.spine.last() {
            self[parent].child = Some(pos);
        }
        self.current = Some(pos);
        pos
    }

    pub(super) fn append_text(&mut self, start: usize, end: usize) {
        if end > start {
            if let Some(i) = self.current
                && self[i].item.body == ItemBody::Text
                && self[i].item.end == start
            {
                self[i].item.end = end;
                return;
            }
            self.append(Item::new(start, end, ItemBody::Text));
        }
    }

    pub(super) fn push(&mut self) -> usize {
        let cur = self.current.unwrap();
        self.spine.push(cur);
        self.current = self[cur].child;
        cur
    }

    pub(super) fn pop(&mut self) -> Option<usize> {
        let pos = self.spine.pop()?;
        self.current = Some(pos);
        Some(pos)
    }

    pub(super) fn remove_node(&mut self) {
        if let Some(pos) = self.spine.pop() {
            self.current = Some(pos);
            self.nodes.pop();
            self[pos].child = None;
        }
    }

    pub(super) fn peek_grandparent(&self) -> Option<usize> {
        self.spine.len().checked_sub(2).map(|i| self.spine[i])
    }

    pub(super) fn is_in_table(&self) -> bool {
        for &i in self.spine.iter().rev() {
            match self[i].item.body {
                ItemBody::Table(_) => return true,
                ItemBody::Tag(
                    TagEnd::TableHead
                    | TagEnd::TableRow
                    | TagEnd::TableCell
                    | TagEnd::Emphasis
                    | TagEnd::Strong
                    | TagEnd::Strikethrough,
                )
                | ItemBody::Link(..) => {}
                _ => return false,
            }
        }
        false
    }
}

impl Index<usize> for Tree {
    type Output = Node;
    fn index(&self, pos: usize) -> &Node {
        &self.nodes[pos]
    }
}

impl IndexMut<usize> for Tree {
    fn index_mut(&mut self, pos: usize) -> &mut Node {
        &mut self.nodes[pos]
    }
}

pub(super) fn scan_containers(tree: &Tree, ls: &mut LineStart<'_>, options: Options) -> usize {
    let mut cursor = 0;
    for &node in &tree.spine {
        let save = ls.clone();
        let ok = match tree[node].item.body {
            ItemBody::Tag(TagEnd::BlockQuote(..)) => {
                let _ = ls.scan_space(BLOCK_INDENT_COLUMNS_MAX);
                ls.scan_blockquote_marker()
            }
            ItemBody::ListItem(indent) => ls.scan_space(indent) || ls.is_at_end_of_line(),
            ItemBody::FootnoteDefinition(..) if options.contains(Options::ENABLE_FOOTNOTES) => {
                ls.scan_space(CODE_INDENT_COLUMNS) || ls.is_at_end_of_line()
            }
            _ => true,
        };
        if !ok {
            *ls = save;
            break;
        }
        cursor += 1;
    }
    cursor
}

fn skip_containers(tree: &Tree, bytes: &[u8], options: Options) -> usize {
    let mut ls = LineStart::new(bytes);
    let _ = scan_containers(tree, &mut ls, options);
    ls.index
}

pub struct Parser<'input> {
    text: &'input str,
    options: Options,
    tree: Tree,
    allocations: Allocations<'input>,
    html_guard: HtmlScanGuard,
    link_expansion_limit: usize,
    inline_stack: InlineStack,
    link_stack: Vec<(usize, Option<bool>)>,
    disabled_links: usize,
    code_delims: HashMap<usize, VecDeque<usize>>,
}

impl<'input> Parser<'input> {
    pub fn new_ext(text: &'input str, options: Options) -> Self {
        let (mut tree, allocations) = run_first_pass(text, options);
        tree.current = (tree.nodes.len() > 1).then_some(1);
        tree.spine.clear();
        Self {
            text,
            options,
            tree,
            allocations,
            html_guard: HtmlScanGuard::default(),
            link_expansion_limit: text.len().max(LINK_REFERENCE_EXPANSION_BYTES_MIN),
            inline_stack: InlineStack::default(),
            link_stack: Vec::new(),
            disabled_links: 0,
            code_delims: HashMap::new(),
        }
    }

    pub const fn into_offset_iter(self) -> OffsetIter<'input> {
        OffsetIter { inner: self }
    }

    fn finish_link(
        &mut self,
        open: usize,
        end: usize,
        next_node: Option<usize>,
        link: (LinkType, CowStr<'input>, CowStr<'input>, CowStr<'input>),
        is_image: bool,
    ) {
        self.allocations.links.push(link);
        self.tree[open].item.body = ItemBody::Link(self.allocations.links.len() - 1, is_image);
        self.tree[open].next = next_node;
        self.tree[open].item.end = end;
        if !is_image {
            for (_, kind) in &mut self.link_stack[self.disabled_links..] {
                if *kind == Some(false) {
                    *kind = None;
                }
            }
            self.disabled_links = self.link_stack.len();
        }
    }

    fn resolve_code(&mut self, cur: usize, n: usize, bs: bool) {
        if n == 0 {
            self.tree[cur].item.body = ItemBody::Text;
            return;
        }
        if self.code_delims.is_empty() {
            let mut s = self.tree[cur].next;
            while let Some(idx) = s {
                if let ItemBody::MaybeCode(c, _) = self.tree[idx].item.body {
                    if c == n {
                        self.make_code_span(cur, idx, bs);
                        self.code_delims.clear();
                        return;
                    }
                    self.code_delims.entry(c).or_default().push_back(idx);
                }
                s = self.tree[idx].next;
            }
            self.tree[cur].item.body = ItemBody::Text;
        } else if let Some(close) = self
            .code_delims
            .get_mut(&n)
            .and_then(|q| std::iter::from_fn(|| q.pop_front()).find(|&idx| idx > cur))
        {
            self.make_code_span(cur, close, bs);
        } else {
            self.tree[cur].item.body = ItemBody::Text;
        }
    }

    fn handle_inline_links(&mut self) {
        let (mut current, mut previous) = (self.tree.current, None);
        let block_text = &self.text[..self.tree[*self.tree.spine.last().unwrap()].item.end];

        while let Some(mut cur) = current {
            match self.tree[cur].item.body {
                ItemBody::MaybeHtml => {
                    let next = self.tree[cur].next;
                    let resolved = next.and_then(|n| {
                        let start = self.tree[n].item.start;
                        if let Some((end, uri, kind)) = scan_autolink(block_text, start) {
                            self.tree.nodes.push(Node {
                                child: None,
                                next: None,
                                item: Item::new(
                                    self.tree[cur].item.start + 1,
                                    end - 1,
                                    ItemBody::Text,
                                ),
                            });
                            let child = self.tree.nodes.len() - 1;
                            self.allocations
                                .links
                                .push((kind, uri, "".into(), "".into()));
                            Some((
                                end,
                                ItemBody::Link(self.allocations.links.len() - 1, false),
                                Some(child),
                            ))
                        } else {
                            let bytes = block_text.as_bytes();
                            let html = match *bytes.get(start)? {
                                b'!' | b'?' => {
                                    scan_inline_html_special(bytes, start, &mut self.html_guard)
                                        .map(|e| (Vec::new(), e))
                                }
                                _ => scan_html_block_inner(
                                    &bytes[start - 1..],
                                    Some(&|b| skip_containers(&self.tree, b, self.options)),
                                )
                                .map(|(sp, len)| (sp, len + start - 1)),
                            }?;
                            let id = (!html.0.is_empty()).then(|| {
                                self.allocations.alloc_string(
                                    String::from_utf8(html.0).expect("invalid utf8").into(),
                                )
                            });
                            Some((html.1, ItemBody::InlineHtml(id), None))
                        }
                    });
                    if let Some((end, body, child)) = resolved {
                        let node = scan_nodes_to_index(&self.tree, next, end);
                        self.tree[cur].item.body = body;
                        self.tree[cur].item.end = end;
                        self.tree[cur].next = node;
                        if child.is_some() {
                            self.tree[cur].child = child;
                        }
                        (previous, current) = (current, node);
                        if let Some(n) = current {
                            self.tree[n].item.start = max(self.tree[n].item.start, end);
                        }
                        continue;
                    }
                    self.tree[cur].item.body = ItemBody::Text;
                }
                ItemBody::MaybeCode(n, bs) => self.resolve_code(cur, n - usize::from(bs), bs),
                ItemBody::MaybeLinkOpen(is_image) => {
                    self.tree[cur].item.body = ItemBody::Text;
                    self.link_stack.push((cur, Some(is_image)));
                }
                ItemBody::MaybeLinkClose(could_be_ref) => {
                    self.tree[cur].item.body = ItemBody::Text;
                    let top = self.link_stack.pop();
                    self.disabled_links = self.disabled_links.min(self.link_stack.len());
                    if let Some((open, Some(is_image))) = top {
                        if !is_image
                            && matches!(
                                self.tree[*self.tree.spine.last().unwrap()].item.body,
                                ItemBody::Link(_, false)
                            )
                        {
                            continue;
                        }
                        let next = self.tree[cur].next;
                        if let Some((end, url, title)) =
                            self.scan_inline_link(block_text, self.tree[cur].item.end, next)
                        {
                            let next_node = scan_nodes_to_index(&self.tree, next, end);
                            if let Some(prev) = previous {
                                self.tree[prev].next = None;
                            }
                            self.tree[open].child = self.tree[open].next;
                            self.finish_link(
                                open,
                                end,
                                next_node,
                                (LinkType::Inline, url, title, "".into()),
                                is_image,
                            );
                            if let Some(n) = next_node {
                                self.tree[n].item.start = max(self.tree[n].item.start, end);
                            }
                            (cur, current) = (open, Some(open));
                        } else {
                            let (node_after, link_type, label) =
                                match scan_reference(&self.tree, block_text, next, self.options) {
                                    Some((Some(l), end)) => {
                                        let Some(close) =
                                            scan_nodes_to_index(&self.tree, next, end - 1)
                                        else {
                                            continue;
                                        };
                                        self.tree[close].item.body =
                                            ItemBody::MaybeLinkClose(false);
                                        (
                                            self.tree[close].next,
                                            LinkType::Reference,
                                            Some((false, l, end)),
                                        )
                                    }
                                    other => {
                                        if !could_be_ref {
                                            continue;
                                        }
                                        let (after, lt) = match other {
                                            Some((None, cn)) => {
                                                ((cn != 0).then_some(cn), LinkType::Collapsed)
                                            }
                                            _ => (next, LinkType::Shortcut),
                                        };
                                        let (s, e) =
                                            (self.tree[open].item.end - 1, self.tree[cur].item.end);
                                        let lbl = scan_link_label(
                                            &self.tree,
                                            &self.text[s..e],
                                            self.options,
                                        )
                                        .filter(|(_, _, i)| s + i == e)
                                        .map(|(is_fn, l, _)| (is_fn, l, e));
                                        (after, lt, lbl)
                                    }
                                };

                            match label {
                                Some((true, name, end))
                                    if self
                                        .allocations
                                        .footnotes
                                        .contains(&LinkLabel(name.clone())) =>
                                {
                                    let id = self.allocations.alloc_string(name);
                                    let fn_idx = if is_image {
                                        let split = self.tree[open].item.start + 1;
                                        self.tree[open] = Node {
                                            child: None,
                                            next: Some(cur),
                                            item: Item::new(
                                                self.tree[open].item.start,
                                                split,
                                                ItemBody::SynthesizeChar('!'),
                                            ),
                                        };
                                        self.tree[cur].item.start = split;
                                        cur
                                    } else {
                                        open
                                    };
                                    self.tree[fn_idx].next = next;
                                    self.tree[fn_idx].child = None;
                                    self.tree[fn_idx].item.body = ItemBody::FootnoteReference(id);
                                    self.tree[fn_idx].item.end = end;
                                    (previous, current) = (Some(fn_idx), next);
                                    self.link_stack.clear();
                                    self.disabled_links = 0;
                                    continue;
                                }
                                Some((false, link_label, end)) if self.link_expansion_limit > 0 => {
                                    if let Some((url, title)) = self
                                        .allocations
                                        .ref_defs
                                        .get(&LinkLabel(link_label.clone()))
                                        .cloned()
                                    {
                                        self.link_expansion_limit = self
                                            .link_expansion_limit
                                            .saturating_sub(url.len() + title.len());
                                        let label_node = self.tree[open].next;
                                        if label_node != current {
                                            self.tree[open].child = label_node;
                                            if let Some(prev) = previous {
                                                self.tree[prev].next = None;
                                            }
                                        }
                                        self.finish_link(
                                            open,
                                            end,
                                            node_after,
                                            (link_type, url, title, link_label),
                                            is_image,
                                        );
                                        (cur, current) = (open, Some(open));
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                _ => {}
            }
            (previous, current) = (current, self.tree[cur].next);
        }
        self.link_stack.clear();
        self.disabled_links = 0;
        self.code_delims.clear();
    }

    fn handle_emphasis_and_hard_break(&mut self) {
        let (mut previous, mut current) = (None, self.tree.current);
        let (mut single_open, mut double_open) = (None, false);

        while let Some(mut cur) = current {
            match self.tree[cur].item.body {
                ItemBody::MaybeEmphasis(mut count, can_open, can_close) => {
                    let run_len = count;
                    let byte = self.text.as_bytes()[self.tree[cur].item.start];
                    let both = can_open && can_close;
                    if can_close {
                        while let Some(el) =
                            self.inline_stack
                                .find_match(&mut self.tree, byte, run_len, both)
                        {
                            if let Some(prev) = previous {
                                self.tree[prev].next = None;
                            }
                            let matched = min(count, el.count);
                            let (mut end, mut start) = (cur - 1, el.start + el.count);
                            let target = start - matched;
                            while start > target {
                                let inc = if start > target + 1 { 2 } else { 1 };
                                let body = if byte == b'~' {
                                    if self.options.contains(Options::ENABLE_STRIKETHROUGH) {
                                        ItemBody::Tag(TagEnd::Strikethrough)
                                    } else {
                                        ItemBody::Text
                                    }
                                } else {
                                    ItemBody::Tag(if inc == 2 {
                                        TagEnd::Strong
                                    } else {
                                        TagEnd::Emphasis
                                    })
                                };
                                (start, end) = (start - inc, end + inc);
                                self.tree[start].item.body = body;
                                self.tree[start].item.end = self.tree[end].item.end;
                                self.tree[start].child = Some(start + inc);
                                self.tree[start].next = None;
                            }
                            previous = Some(target);
                            current = self.tree[cur + matched - 1].next;
                            self.tree[target].next = current;
                            if el.count > matched {
                                self.inline_stack.push(InlineElement {
                                    count: el.count - matched,
                                    ..el
                                });
                            }
                            count -= matched;
                            if count > 0 {
                                cur = current.unwrap();
                            } else {
                                break;
                            }
                        }
                    }
                    if count > 0 {
                        if can_open {
                            self.inline_stack.push(InlineElement {
                                start: cur,
                                run_len,
                                count,
                                delimiter: byte,
                                both,
                            });
                        } else {
                            for k in 0..count {
                                self.tree[cur + k].item.body = ItemBody::Text;
                            }
                        }
                        let last = cur + count - 1;
                        (previous, current) = (Some(last), self.tree[last].next);
                    }
                }
                ItemBody::MaybeSmartQuote(byte, can_open, can_close) => {
                    self.tree[cur].item.body = ItemBody::SynthesizeChar(if byte == b'\'' {
                        if let (Some(open), true) = (single_open, can_close) {
                            self.tree[open].item.body = ItemBody::SynthesizeChar('‘');
                            single_open = None;
                        } else if can_open {
                            single_open = Some(cur);
                        }
                        '’'
                    } else if can_close && double_open {
                        double_open = false;
                        '”'
                    } else {
                        double_open |= can_open;
                        '“'
                    });
                    (previous, current) = (current, self.tree[cur].next);
                }
                ItemBody::HardBreak(true) => {
                    if self.tree[cur].next.is_none() {
                        self.tree[cur].item.body = ItemBody::SynthesizeChar('\\');
                    }
                    (previous, current) = (current, self.tree[cur].next);
                }
                _ => (previous, current) = (current, self.tree[cur].next),
            }
        }
        self.inline_stack.pop_all(&mut self.tree);
    }

    fn scan_inline_link(
        &self,
        text: &'input str,
        mut i: usize,
        node: Option<usize>,
    ) -> Option<(usize, CowStr<'input>, CowStr<'input>)> {
        let bytes = text.as_bytes();
        if bytes.get(i) != Some(&b'(') {
            return None;
        }
        i += 1;
        let skip_sep = |idx: &mut usize| {
            *idx += scan_ws(&bytes[*idx..]);
            if let Some(eol) = scan_eol(&bytes[*idx..]) {
                *idx += eol + skip_containers(&self.tree, &bytes[*idx + eol..], self.options);
            }
            *idx += scan_ws(&bytes[*idx..]);
        };
        skip_sep(&mut i);
        let (dest_len, dest) = scan_link_destination(text, i, LINK_DESTINATION_PARENTHESES_MAX)?;
        let destination = unescape(dest, self.tree.is_in_table());
        i += dest_len;
        skip_sep(&mut i);
        let title = if let Some((len, parsed)) =
            scan_title(text, i, self.tree.is_in_table(), |_, pos| {
                Some(
                    scan_nodes_to_index(&self.tree, node, pos + 1)
                        .map(|n| self.tree[n].item.start)
                        .filter(|&s| s > pos),
                )
            }) {
            i += len;
            skip_sep(&mut i);
            parsed
        } else {
            "".into()
        };
        (bytes.get(i) == Some(&b')')).then_some((i + 1, destination, title))
    }

    fn make_code_span(&mut self, open: usize, close: usize, preceding_bs: bool) {
        let spanned = &self.text[self.tree[open].item.end..self.tree[close].item.start];
        let bytes = spanned.as_bytes();
        let (mut buf, mut mark, mut i) = (None::<String>, 0, 0);
        while i < bytes.len() {
            let nl = matches!(bytes[i], b'\r' | b'\n');
            if nl
                || (bytes[i] == b'\\' && bytes.get(i + 1) == Some(&b'|') && self.tree.is_in_table())
            {
                let b = buf.get_or_insert_with(|| String::with_capacity(bytes.len()));
                b.push_str(&spanned[mark..i]);
                b.push(if nl { ' ' } else { '|' });
                i += if nl {
                    1 + skip_containers(&self.tree, &bytes[i + 1..], self.options)
                } else {
                    2
                };
                mark = i;
            } else {
                i += 1;
            }
        }
        let source = match &mut buf {
            Some(b) => {
                b.push_str(&spanned[mark..]);
                &b[..]
            }
            None => spanned,
        };
        let strip =
            source.starts_with(' ') && source.ends_with(' ') && source.bytes().any(|b| b != b' ');
        let s: CowStr<'input> = match (buf, strip) {
            (Some(mut b), true) => {
                b.remove(0);
                b.pop();
                b.into()
            }
            (Some(b), false) => b.into(),
            (None, true) => spanned[1..(spanned.len() - 1).max(1)].into(),
            (None, false) => spanned.into(),
        };
        let id = self.allocations.alloc_string(s);
        if preceding_bs {
            let split = self.tree[open].item.start + 1;
            self.tree[open].item = Item::new(self.tree[open].item.start, split, ItemBody::Text);
            self.tree[open].next = Some(close);
            self.tree[close].item.body = ItemBody::Code(id);
            self.tree[close].item.start = split;
        } else {
            self.tree[open].item.body = ItemBody::Code(id);
            self.tree[open].item.end = self.tree[close].item.end;
            self.tree[open].next = self.tree[close].next;
        }
    }

    fn next_event(&mut self) -> Option<(Event<'input>, Range<usize>)> {
        loop {
            let Some(mut cur) = self.tree.current else {
                let idx = self.tree.pop()?;
                let item = self.tree[idx].item;
                self.tree.current = self.tree[idx].next;
                if item.body == ItemBody::TightParagraph {
                    continue;
                }
                assert!(item.start <= item.end);
                return Some((Event::End(body_to_tag_end(item.body)), item.start..item.end));
            };
            if self.tree[cur].item.body == ItemBody::TightParagraph {
                self.tree.push();
                let Some(child) = self.tree.current else {
                    continue;
                };
                cur = child;
            }
            if matches!(
                self.tree[cur].item.body,
                ItemBody::MaybeEmphasis(..)
                    | ItemBody::MaybeSmartQuote(..)
                    | ItemBody::MaybeCode(..)
                    | ItemBody::MaybeHtml
                    | ItemBody::MaybeLinkOpen(_)
                    | ItemBody::MaybeLinkClose(_)
            ) {
                self.handle_inline_links();
                self.handle_emphasis_and_hard_break();
            }
            let item = self.tree[cur].item;
            let event = item_to_event(item, self.text, &mut self.allocations);
            if matches!(event, Event::Start(..)) {
                self.tree.push();
            } else {
                self.tree.current = self.tree[cur].next;
            }
            assert!(item.start <= item.end);
            return Some((event, item.start..item.end));
        }
    }
}

pub struct OffsetIter<'a> {
    inner: Parser<'a>,
}

impl<'a> Iterator for OffsetIter<'a> {
    type Item = (Event<'a>, Range<usize>);
    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next_event()
    }
}

impl FusedIterator for OffsetIter<'_> {}

impl<'a> Iterator for Parser<'a> {
    type Item = Event<'a>;
    fn next(&mut self) -> Option<Event<'a>> {
        self.next_event().map(|(ev, _)| ev)
    }
}

impl FusedIterator for Parser<'_> {}

#[derive(Copy, Clone)]
struct InlineElement {
    start: usize,
    count: usize,
    run_len: usize,
    delimiter: u8,
    both: bool,
}

#[derive(Clone, Default)]
struct InlineStack {
    stack: Vec<InlineElement>,
    lower_bounds: [usize; 9],
}

impl InlineStack {
    fn pop_all(&mut self, tree: &mut Tree) {
        for el in self.stack.drain(..) {
            for k in 0..el.count {
                tree[el.start + k].item.body = ItemBody::Text;
            }
        }
        self.lower_bounds = [0; 9];
    }

    fn find_match(
        &mut self,
        tree: &mut Tree,
        byte: u8,
        run_len: usize,
        both: bool,
    ) -> Option<InlineElement> {
        let (slot, nb) = match byte {
            b'_' => (6 + run_len % 3, 0),
            b'*' => (2 + run_len % 3, 1),
            _ => (5, 5),
        };
        let lb = if both {
            self.lower_bounds[slot]
        } else {
            min(self.lower_bounds[slot], self.lower_bounds[nb])
        }
        .min(self.stack.len());

        let found = self.stack[lb..]
            .iter()
            .copied()
            .enumerate()
            .rfind(|(_, el)| {
                (byte != b'~' || run_len == el.run_len)
                    && el.delimiter == byte
                    && (!both && !el.both
                        || !(run_len + el.run_len).is_multiple_of(3)
                        || run_len.is_multiple_of(3))
            });

        if let Some((idx, el)) = found {
            let m = idx + lb;
            for skipped in &self.stack[m + 1..] {
                for k in 0..skipped.count {
                    tree[skipped.start + k].item.body = ItemBody::Text;
                }
            }
            self.stack.truncate(m);
            self.lower_bounds.iter_mut().for_each(|b| *b = (*b).min(m));
            Some(el)
        } else {
            let len = self.stack.len();
            if byte != b'_' || both {
                self.lower_bounds[slot] = len;
            }
            if !both {
                self.lower_bounds[nb] = len;
            }
            None
        }
    }

    fn push(&mut self, el: InlineElement) {
        if el.delimiter == b'~' {
            self.lower_bounds[5] = self.lower_bounds[5].min(self.stack.len());
        }
        self.stack.push(el);
    }
}

fn scan_nodes_to_index(tree: &Tree, mut node: Option<usize>, index: usize) -> Option<usize> {
    while let Some(n) = node {
        if tree[n].item.end <= index {
            node = tree[n].next;
        } else {
            break;
        }
    }
    node
}

fn scan_link_label<'t>(
    tree: &Tree,
    text: &'t str,
    options: Options,
) -> Option<(bool, CowStr<'t>, usize)> {
    let bytes = text.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'[' {
        return None;
    }
    if options.contains(Options::ENABLE_FOOTNOTES)
        && bytes[1] == b'^'
        && bytes.get(2) != Some(&b']')
        && let Some((i, s)) = scan_link_label_rest(&text[2..], &|_| None, tree.is_in_table())
    {
        return Some((true, s, i + 2));
    }
    let (i, s) = scan_link_label_rest(
        &text[1..],
        &|b| Some(skip_containers(tree, b, options)),
        tree.is_in_table(),
    )?;
    Some((false, s, i + 1))
}

fn scan_reference<'b>(
    tree: &Tree,
    text: &'b str,
    current: Option<usize>,
    options: Options,
) -> Option<(Option<CowStr<'b>>, usize)> {
    let cur = current?;
    let start = tree[cur].item.start;
    if text.as_bytes()[start..].starts_with(b"[]") {
        Some((None, tree[tree[cur].next.unwrap()].next.unwrap_or(0)))
    } else if let Some((false, label, i)) = scan_link_label(tree, &text[start..], options) {
        Some((Some(label), start + i))
    } else {
        None
    }
}

#[derive(Clone, Default)]
pub(super) struct Allocations<'a> {
    pub ref_defs: HashMap<LinkLabel<'a>, (CowStr<'a>, CowStr<'a>)>,
    pub footnotes: HashSet<LinkLabel<'a>>,
    pub alignments: Vec<Vec<Alignment>>,
    links: Vec<(LinkType, CowStr<'a>, CowStr<'a>, CowStr<'a>)>,
    strings: Vec<CowStr<'a>>,
}

impl<'a> Allocations<'a> {
    pub(super) fn new() -> Self {
        Self {
            links: Vec::with_capacity(128),
            ..Self::default()
        }
    }

    pub(super) fn alloc_string(&mut self, s: CowStr<'a>) -> usize {
        self.strings.push(s);
        self.strings.len() - 1
    }

    pub(super) fn alloc_alignment(&mut self, alignment: Vec<Alignment>) -> usize {
        self.alignments.push(alignment);
        self.alignments.len() - 1
    }

    fn take_string(&mut self, i: usize) -> CowStr<'a> {
        std::mem::replace(&mut self.strings[i], "".into())
    }
}

#[derive(Clone, Default)]
pub(super) struct HtmlScanGuard {
    pub cdata: usize,
    pub processing: usize,
    pub declaration: usize,
    pub comment: usize,
}

fn body_to_tag_end(body: ItemBody) -> TagEnd {
    match body {
        ItemBody::Tag(end) => end,
        ItemBody::Link(_, false) => TagEnd::Link,
        ItemBody::Link(_, true) => TagEnd::Image,
        ItemBody::CodeBlock(_) => TagEnd::CodeBlock,
        ItemBody::List(_, byte, _) => TagEnd::List(byte == b'.' || byte == b')'),
        ItemBody::ListItem(_) => TagEnd::Item,
        ItemBody::Table(_) => TagEnd::Table,
        ItemBody::FootnoteDefinition(_) => TagEnd::FootnoteDefinition,
        _ => panic!("unexpected item body {:?}", body),
    }
}

fn item_to_event<'a>(item: Item, text: &'a str, alloc: &mut Allocations<'a>) -> Event<'a> {
    let tag = match item.body {
        ItemBody::Text => return Event::Text(text[item.start..item.end].into()),
        ItemBody::Code(i) => return Event::Code(alloc.take_string(i)),
        ItemBody::SynthesizeText(i) => return Event::Text(alloc.take_string(i)),
        ItemBody::SynthesizeChar(ch) => return Event::Text(ch.into()),
        ItemBody::Html => return Event::Html(text[item.start..item.end].into()),
        ItemBody::InlineHtml(None) => return Event::InlineHtml(text[item.start..item.end].into()),
        ItemBody::InlineHtml(Some(i)) => return Event::InlineHtml(alloc.take_string(i)),
        ItemBody::SoftBreak => return Event::SoftBreak,
        ItemBody::HardBreak(_) => return Event::HardBreak,
        ItemBody::FootnoteReference(i) => return Event::FootnoteReference(alloc.take_string(i)),
        ItemBody::TaskListMarker(c) => return Event::TaskListMarker(c),
        ItemBody::Rule => return Event::Rule,
        ItemBody::Tag(TagEnd::HtmlBlock) => Tag::HtmlBlock,
        ItemBody::Tag(TagEnd::Paragraph) => Tag::Paragraph,
        ItemBody::Tag(TagEnd::Emphasis) => Tag::Emphasis,
        ItemBody::Tag(TagEnd::Strong) => Tag::Strong,
        ItemBody::Tag(TagEnd::Strikethrough) => Tag::Strikethrough,
        ItemBody::Tag(TagEnd::Heading(level)) => Tag::Heading { level },
        ItemBody::Tag(TagEnd::BlockQuote(kind)) => Tag::BlockQuote(kind),
        ItemBody::Tag(TagEnd::TableHead) => Tag::TableHead,
        ItemBody::Tag(TagEnd::TableRow) => Tag::TableRow,
        ItemBody::Tag(TagEnd::TableCell) => Tag::TableCell,
        ItemBody::Link(i, is_image) => {
            let (link_type, dest_url, title, id) = std::mem::replace(
                &mut alloc.links[i],
                (LinkType::ShortcutUnknown, "".into(), "".into(), "".into()),
            );
            if is_image {
                Tag::Image {
                    link_type,
                    dest_url,
                    title,
                    id,
                }
            } else {
                Tag::Link {
                    link_type,
                    dest_url,
                    title,
                    id,
                }
            }
        }
        ItemBody::CodeBlock(Some(i)) => Tag::CodeBlock(CodeBlockKind::Fenced(alloc.take_string(i))),
        ItemBody::CodeBlock(None) => Tag::CodeBlock(CodeBlockKind::Indented),
        ItemBody::List(_, byte, start) => {
            Tag::List((byte == b'.' || byte == b')').then_some(start))
        }
        ItemBody::ListItem(_) => Tag::Item,
        ItemBody::Table(i) => Tag::Table(std::mem::take(&mut alloc.alignments[i])),
        ItemBody::FootnoteDefinition(i) => Tag::FootnoteDefinition(alloc.take_string(i)),
        _ => panic!("unexpected item body {:?}", item.body),
    };
    Event::Start(tag)
}
