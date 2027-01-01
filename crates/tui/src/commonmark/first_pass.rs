use super::parse::{
    Allocations, Item, ItemBody, LINK_DESTINATION_PARENTHESES_MAX, Tree, scan_containers,
};
use super::scan::*;
use super::{Alignment, CowStr, HeadingLevel, Options, TagEnd};

#[derive(PartialEq, Eq, Copy, Clone)]
enum TableParseMode {
    Scan,
    Active,
    Disabled,
}

pub(super) fn run_first_pass(text: &str, options: Options) -> (Tree, Allocations<'_>) {
    FirstPass {
        text,
        tree: Tree::with_capacity(128.max(text.len() / 32)),
        begin_list_item: None,
        last_line_blank: false,
        allocations: Allocations::new(),
        options,
        lookup: special_bytes(options),
    }
    .run()
}

struct FirstPass<'a> {
    text: &'a str,
    tree: Tree,
    begin_list_item: Option<usize>,
    last_line_blank: bool,
    allocations: Allocations<'a>,
    options: Options,
    lookup: [bool; 256],
}

impl<'a> FirstPass<'a> {
    fn run(mut self) -> (Tree, Allocations<'a>) {
        let mut i = 0;
        while i < self.text.len() {
            i = self.parse_block(i);
        }
        while !self.tree.spine.is_empty() {
            self.pop(i);
        }
        (self.tree, self.allocations)
    }

    fn emit(&mut self, begin: &mut usize, start: usize, end: usize, body: ItemBody) {
        self.tree.append_text(*begin, start);
        self.tree.append(Item::new(start, end, body));
        *begin = end;
    }

    fn parse_block(&mut self, mut start_index: usize) -> usize {
        let bytes = self.text.as_bytes();
        let mut ls = LineStart::new(&bytes[start_index..]);
        for _ in scan_containers(&self.tree, &mut ls, self.options)..self.tree.spine.len() {
            self.pop(start_index);
        }

        loop {
            let save = ls.clone();
            let outer_indent = ls.scan_space_up_to(CODE_INDENT_COLUMNS);
            if outer_indent >= CODE_INDENT_COLUMNS {
                ls = save;
                break;
            }
            let cstart = start_index + ls.index;
            if self.options.contains(Options::ENABLE_FOOTNOTES)
                && let Some(n) = self.parse_footnote(cstart)
            {
                start_index = cstart + n;
                ls = LineStart::new(&bytes[start_index..]);
                continue;
            }
            if let Some((marker, start_num, indent)) = ls.scan_list_marker(outer_indent) {
                let after = start_index + ls.index;
                self.continue_list(cstart - outer_indent, marker, start_num);
                self.tree.append(Item::new(
                    cstart - outer_indent,
                    after,
                    ItemBody::ListItem(indent),
                ));
                self.tree.push();
                if let Some(n) = scan_blank_line(&bytes[after..]) {
                    self.begin_list_item = Some(after + n);
                    return after + n;
                }
                if self.options.contains(Options::ENABLE_TASKLISTS)
                    && let Some(checked) = ls.scan_task_list_marker()
                {
                    let task = Item::new(
                        after,
                        start_index + ls.index,
                        ItemBody::TaskListMarker(checked),
                    );
                    if let Some(n) = scan_blank_line(&bytes[task.end..]) {
                        self.tree.append(task);
                        self.begin_list_item = Some(task.end + n);
                        return task.end + n;
                    }
                    ls.scan_all_space();
                    return self.parse_paragraph(start_index + ls.index, Some(task));
                }
            } else if ls.scan_blockquote_marker() {
                let kind = self
                    .options
                    .contains(Options::ENABLE_GFM)
                    .then(|| ls.scan_blockquote_tag())
                    .flatten();
                self.finish_list(start_index);
                self.tree.append(Item::new(
                    cstart,
                    0,
                    ItemBody::Tag(TagEnd::BlockQuote(kind)),
                ));
                self.tree.push();
                if kind.is_some() {
                    let i = start_index + ls.index;
                    let Some(lazy) = self.scan_continuation_line(&bytes[i..], None, true) else {
                        return i;
                    };
                    (ls, start_index) = (lazy, i);
                    break;
                }
            } else {
                ls = save;
                break;
            }
        }

        let i = start_index + ls.index;
        if let Some(n) = scan_blank_line(&bytes[i..]) {
            match self
                .tree
                .spine
                .last()
                .copied()
                .map(|p| &mut self.tree[p].item.body)
            {
                Some(ItemBody::Tag(TagEnd::BlockQuote(..))) => {}
                Some(ItemBody::ListItem(indent)) if self.begin_list_item.is_some() => {
                    (self.last_line_blank, *indent) = (true, 0);
                }
                _ => self.last_line_blank = true,
            }
            return i + n;
        }

        let rem = ls.spaces_remaining;
        let indent = ls.scan_space_up_to(CODE_INDENT_COLUMNS);
        let i = start_index + ls.index;
        let tail = &bytes[i..];
        if indent == CODE_INDENT_COLUMNS {
            self.finish_list(start_index);
            return self.parse_indented_code_block(i, ls.spaces_remaining);
        }
        if tail[0] == b'<' {
            let end_tag = get_html_end_tag(&tail[1..]);
            if end_tag.is_some()
                || starts_html_block_type_6(&tail[1..])
                || scan_html_block_inner(tail, None)
                    .and_then(|(_, n)| scan_blank_line(&tail[n..]))
                    .is_some()
            {
                self.finish_list(start_index);
                return self.parse_html_block(i, end_tag, rem, indent);
            }
        }
        if let Ok(n) = scan_thematic_break(tail) {
            self.finish_list(start_index);
            self.tree.append(Item::new(i, i + n, ItemBody::Rule));
            return i + n;
        }
        if let Some(level) = scan_atx_heading(tail) {
            self.finish_list(start_index);
            return self.parse_atx_heading(i, level);
        }
        if let Some((n, ch)) = scan_code_fence(tail) {
            self.finish_list(start_index);
            return self.parse_fenced_code_block(i, indent, ch, n);
        }

        while let Some((n, label, def)) = self.parse_ref_def_total(start_index + ls.index) {
            self.allocations.ref_defs.entry(label).or_insert(def);
            let next = start_index + ls.index + n;
            let Some(nl) = scan_blank_line(&bytes[next..]) else {
                self.finish_list(start_index);
                return next;
            };
            let after = next + nl;
            if let Some(lazy) = self.scan_continuation_line(&bytes[after..], None, true) {
                (ls, start_index) = (lazy, after);
            } else {
                self.finish_list(start_index);
                return after;
            }
        }

        self.parse_paragraph(start_index + ls.index, None)
    }

    fn scan_continuation_line<'input>(
        &self,
        bytes: &'input [u8],
        setext_needs_container: Option<bool>,
        scan_all_space: bool,
    ) -> Option<LineStart<'input>> {
        let mut ls = LineStart::new(bytes);
        let cur_container =
            scan_containers(&self.tree, &mut ls, self.options) == self.tree.spine.len();
        if !ls.scan_space(CODE_INDENT_COLUMNS) {
            let suffix = &bytes[ls.index..];
            if self.scan_paragraph_interrupt(suffix, cur_container)
                || setext_needs_container.is_some_and(|need| {
                    (!need || cur_container) && scan_setext_heading(suffix).is_some()
                })
            {
                return None;
            }
        }
        if scan_all_space {
            ls.scan_all_space();
        }
        Some(ls)
    }

    fn parse_table(&mut self, cols: usize, head_start: usize, body_start: usize) -> Option<usize> {
        let bytes = self.text.as_bytes();
        let mut missing = 0;
        let (_, head) = self.parse_table_row(head_start, cols, &mut missing)?;
        self.tree[head].item.body = ItemBody::Tag(TagEnd::TableHead);
        let mut i = body_start;
        loop {
            let mut ls = LineStart::new(&bytes[i..]);
            if scan_containers(&self.tree, &mut ls, self.options) != self.tree.spine.len() {
                break;
            }
            ls.scan_all_space();
            let row_start = i + ls.index;
            if scan_paragraph_interrupt_no_table(
                &bytes[row_start..],
                true,
                self.options.contains(Options::ENABLE_FOOTNOTES),
                &self.tree,
            ) {
                break;
            }
            let Some((next, _)) = self.parse_table_row(row_start, cols, &mut missing) else {
                break;
            };
            i = next;
        }
        self.pop(i);
        Some(i)
    }

    fn parse_table_row(
        &mut self,
        mut i: usize,
        cols: usize,
        missing: &mut usize,
    ) -> Option<(usize, usize)> {
        let bytes = self.text.as_bytes();
        let (mut cells, mut final_cell, old_cur) = (0, None, self.tree.current);
        let row = self
            .tree
            .append(Item::new(i, 0, ItemBody::Tag(TagEnd::TableRow)));
        self.tree.push();

        loop {
            i += usize::from(bytes.get(i) == Some(&b'|'));
            let cell_start = i;
            i += scan_ws(&bytes[i..]);
            if let Some(eol) = scan_eol(&bytes[i..]) {
                i += eol;
                break;
            }
            let cell = self
                .tree
                .append(Item::new(cell_start, i, ItemBody::Tag(TagEnd::TableCell)));
            self.tree.push();
            let (next, _) = self.parse_line(i, TableParseMode::Active);
            self.tree[cell].item.end = next;
            self.tree.pop();
            (i, cells) = (next, cells + 1);
            if cells == cols {
                final_cell = Some(cell);
            }
        }
        if let (Some(cur), 0) = (old_cur, cells) {
            self.pop(i);
            self.tree[cur].next = None;
            return None;
        }
        for _ in cells..cols {
            if *missing >= (1 << 18) {
                return None;
            }
            *missing += 1;
            self.tree
                .append(Item::new(i, i, ItemBody::Tag(TagEnd::TableCell)));
        }
        if let Some(c) = final_cell {
            self.tree[c].next = None;
        }
        self.pop(i);
        Some((i, row))
    }

    fn parse_paragraph(&mut self, start_index: usize, task_item: Option<Item>) -> usize {
        self.finish_list(start_index);
        let node = self
            .tree
            .append(Item::new(start_index, 0, ItemBody::Tag(TagEnd::Paragraph)));
        self.tree.push();
        if let Some(item) = task_item {
            self.tree.append(item);
        }

        let bytes = self.text.as_bytes();
        let mut i = start_index;
        loop {
            let mode = if self.options.contains(Options::ENABLE_TABLES) && i == start_index {
                TableParseMode::Scan
            } else {
                TableParseMode::Disabled
            };
            let (next, line_break) = self.parse_line(i, mode);
            if let Some(Item {
                body: ItemBody::Table(align_idx),
                ..
            }) = line_break
            {
                let cols = self.allocations.alignments[align_idx].len();
                self.tree[node].item.body = ItemBody::Table(align_idx);
                self.tree[node].child = None;
                self.tree.pop();
                self.tree.push();
                if let Some(end) = self.parse_table(cols, i, next) {
                    return end;
                }
            }

            i = next;
            let mut ls = LineStart::new(&bytes[i..]);
            let cur_container =
                scan_containers(&self.tree, &mut ls, self.options) == self.tree.spine.len();
            let trailing_bs = match line_break {
                Some(Item {
                    start,
                    body: ItemBody::HardBreak(true),
                    ..
                }) if bytes[start] == b'\\' => Some(start),
                _ => None,
            };

            let mut stop = false;
            if !ls.scan_space(CODE_INDENT_COLUMNS) {
                let content = i + ls.index;
                if cur_container
                    && let Some((count, level)) = scan_setext_heading(&bytes[content..])
                {
                    if trailing_bs.is_none()
                        && let Some(cur) = self.tree.current
                    {
                        let hstart = self.tree[*self.tree.spine.last().unwrap()].item.start;
                        let cend = self.tree[cur].item.end;
                        self.tree[cur].item.end = cend
                            - scan_rev_while(&bytes[hstart..cend], is_ascii_whitespace_no_newline);
                    }
                    self.tree[node].item.body = ItemBody::Tag(TagEnd::Heading(level));
                    if let Some(pos) = trailing_bs {
                        self.tree.append_text(pos, pos + 1);
                    }
                    self.pop(content + count);
                    return content + count;
                }
                stop = self.scan_paragraph_interrupt(&bytes[content..], cur_container);
            }
            if !stop {
                ls.scan_all_space();
                stop = ls.is_at_end_of_line();
            }
            if stop {
                if let Some(pos) = trailing_bs {
                    self.tree.append_text(pos, pos + 1);
                }
                break;
            }
            i = next + ls.index;
            if let Some(item) = line_break {
                self.tree.append(item);
            }
        }
        self.pop(i);
        i
    }

    fn match_table_head(
        &self,
        bytes: &[u8],
        line_start: usize,
        next_line: usize,
        pipes: usize,
        last_pipe: usize,
    ) -> Option<(usize, Vec<Alignment>)> {
        let mut ls = LineStart::new(&bytes[next_line..]);
        if scan_containers(&self.tree, &mut ls, self.options) != self.tree.spine.len() {
            return None;
        }
        let head = next_line + ls.index;
        let (head_bytes, align) = scan_table_head(&bytes[head..]);
        if head_bytes == 0 {
            return None;
        }
        let first_pipe = usize::from(bytes[line_start + scan_ws(&bytes[line_start..])] == b'|');
        let cols =
            pipes - first_pipe + usize::from(scan_blank_line(&bytes[last_pipe + 1..]).is_none());
        (align.len() == cols).then_some((head + head_bytes, align))
    }

    fn parse_line(&mut self, start: usize, mode: TableParseMode) -> (usize, Option<Item>) {
        let bytes = self.text.as_bytes();
        let (mut i, mut begin, mut pipes, mut last_pipe) = (start, start, 0, start);
        let mut line_break = None;

        while i < bytes.len() {
            let byte = bytes[i];
            if !self.lookup[byte as usize] {
                i += 1;
                continue;
            }
            match byte {
                b'\n' | b'\r' => {
                    if mode == TableParseMode::Active {
                        break;
                    }
                    let end = i + scan_eol(&bytes[i..]).unwrap();
                    if scan_rev_while(&bytes[..i], |b| b == b'\\') % 2 == 1 && end < bytes.len() {
                        self.tree.append_text(begin, i - 1);
                        return (end, Some(Item::new(i - 1, end, ItemBody::HardBreak(true))));
                    }
                    if mode == TableParseMode::Scan
                        && pipes > 0
                        && let Some((tbl_end, align)) =
                            self.match_table_head(bytes, start, end, pipes, last_pipe)
                    {
                        let idx = self.allocations.alloc_alignment(align);
                        return (tbl_end, Some(Item::new(i, tbl_end, ItemBody::Table(idx))));
                    }
                    let ws = scan_rev_while(&bytes[..i], is_ascii_whitespace_no_newline);
                    self.tree.append_text(begin, i - ws);
                    line_break = Some(if ws >= 2 {
                        Item::new(i - ws, end, ItemBody::HardBreak(false))
                    } else {
                        Item::new(i, end, ItemBody::SoftBreak)
                    });
                    i = end;
                    break;
                }
                b'\\' if bytes.get(i + 1).is_some_and(u8::is_ascii_punctuation) => {
                    self.tree.append_text(begin, i);
                    if bytes[i + 1] == b'`' {
                        let n = 1 + scan_repeat(&bytes[i + 2..], b'`');
                        self.tree
                            .append(Item::new(i + 1, i + 1 + n, ItemBody::MaybeCode(n, true)));
                        (begin, i) = (i + 1 + n, i + n);
                    } else {
                        let step = 1 + usize::from(
                            mode == TableParseMode::Active
                                && bytes.get(i + 1..i + 3) == Some(b"\\|"),
                        );
                        (begin, i) = (i + step, i + step);
                    }
                }
                b'*' | b'_' | b'~' => {
                    let suffix = &self.text[i..];
                    let n = 1 + scan_repeat(&suffix.as_bytes()[1..], byte);
                    let (open, close) =
                        delimiter_run_flags(&self.text[start..], suffix, n, i - start, mode);
                    if (open || close) && (byte != b'~' || n <= 2) {
                        self.tree.append_text(begin, i);
                        for k in 0..n {
                            self.tree.append(Item::new(
                                i + k,
                                i + k + 1,
                                ItemBody::MaybeEmphasis(n - k, open, close),
                            ));
                        }
                        begin = i + n;
                    }
                    i += n - 1;
                }
                b'`' => {
                    let n = 1 + scan_repeat(&bytes[i + 1..], b'`');
                    self.emit(&mut begin, i, i + n, ItemBody::MaybeCode(n, false));
                    i += n - 1;
                }
                b'<' if bytes.get(i + 1) != Some(&b'\\') => {
                    self.emit(&mut begin, i, i + 1, ItemBody::MaybeHtml)
                }
                b'!' if bytes.get(i + 1) == Some(&b'[') => {
                    self.emit(&mut begin, i, i + 2, ItemBody::MaybeLinkOpen(true));
                    i += 1;
                }
                b'[' => self.emit(&mut begin, i, i + 1, ItemBody::MaybeLinkOpen(false)),
                b']' => self.emit(&mut begin, i, i + 1, ItemBody::MaybeLinkClose(true)),
                b'&' => {
                    if let (n, Some(val)) = scan_entity(&bytes[i..]) {
                        let id = self.allocations.alloc_string(val);
                        self.emit(&mut begin, i, i + n, ItemBody::SynthesizeText(id));
                        i += n - 1;
                    }
                }
                b'|' if i == 0 || bytes[i - 1] != b'\\' => {
                    if mode == TableParseMode::Active {
                        break;
                    }
                    (last_pipe, pipes) = (i, pipes + 1);
                }
                b'.' if bytes[i..].starts_with(b"...") => {
                    self.emit(&mut begin, i, i + 3, ItemBody::SynthesizeChar('…'));
                    i += 2;
                }
                b'-' => {
                    let n = 1 + scan_repeat(&bytes[i + 1..], b'-');
                    if n > 1 {
                        let (em, en) = match n % 6 {
                            0 | 3 => (n / 3, 0),
                            2 | 4 => (0, n / 2),
                            1 => (n / 3 - 1, 2),
                            _ => (n / 3, 1),
                        };
                        let body = match (em, en) {
                            (0, 1) => ItemBody::SynthesizeChar('–'),
                            (1, 0) => ItemBody::SynthesizeChar('—'),
                            _ => ItemBody::SynthesizeText(self.allocations.alloc_string(
                                format!("{}{}", "—".repeat(em), "–".repeat(en)).into(),
                            )),
                        };
                        self.emit(&mut begin, i, i + n, body);
                        i += n - 1;
                    }
                }
                b'\'' | b'"' => {
                    let (open, close) = delimiter_run_flags(
                        &self.text[start..],
                        &self.text[i..],
                        1,
                        i - start,
                        mode,
                    );
                    self.emit(
                        &mut begin,
                        i,
                        i + 1,
                        ItemBody::MaybeSmartQuote(byte, open, close),
                    );
                }
                _ => {}
            }
            i += 1;
        }

        if line_break.is_none() {
            let ws = scan_rev_while(&bytes[begin..i], is_ascii_whitespace_no_newline);
            self.tree.append_text(begin, i - ws);
        }
        (i, line_break)
    }

    fn parse_html_block(
        &mut self,
        start: usize,
        end_tag: Option<&str>,
        mut rem: usize,
        mut indent: usize,
    ) -> usize {
        self.tree
            .append(Item::new(start, 0, ItemBody::Tag(TagEnd::HtmlBlock)));
        self.tree.push();
        let bytes = self.text.as_bytes();
        let mut i = start;
        let end_index = loop {
            let line_start = i;
            i += scan_nextline(&bytes[i..]);
            self.append_raw_line(rem.max(indent), line_start, i, true);
            let mut ls = LineStart::new(&bytes[i..]);
            if scan_containers(&self.tree, &mut ls, self.options) < self.tree.spine.len()
                || end_tag.map_or_else(
                    || ls.is_at_end_of_line(),
                    |t| self.text[line_start..i].contains(t),
                )
            {
                break i;
            }
            let next = i + ls.index;
            if next == self.text.len()
                || (end_tag.is_none() && scan_blank_line(&bytes[next..]).is_some())
            {
                break next;
            }
            (i, rem, indent) = (next, ls.spaces_remaining, 0);
        };
        self.pop(end_index);
        i
    }

    fn parse_indented_code_block(&mut self, start: usize, mut rem: usize) -> usize {
        self.tree
            .append(Item::new(start, 0, ItemBody::CodeBlock(None)));
        self.tree.push();
        let bytes = self.text.as_bytes();
        let (mut last_child, mut last_end, mut i) = (None, 0, start);
        self.last_line_blank = false;
        loop {
            let line_start = i;
            i += scan_nextline(&bytes[i..]);
            self.append_raw_line(rem, line_start, i, false);
            if !self.last_line_blank {
                (last_child, last_end) = (self.tree.current, i);
            }
            let mut ls = LineStart::new(&bytes[i..]);
            if scan_containers(&self.tree, &mut ls, self.options) < self.tree.spine.len()
                || !(ls.scan_space(CODE_INDENT_COLUMNS) || ls.is_at_end_of_line())
                || i + ls.index == self.text.len()
            {
                break;
            }
            (i, rem) = (i + ls.index, ls.spaces_remaining);
            self.last_line_blank = scan_blank_line(&bytes[i..]).is_some();
        }
        if let Some(child) = last_child {
            self.tree[child].next = None;
            self.tree[child].item.end = last_end;
        }
        self.pop(last_end);
        i
    }

    fn parse_fenced_code_block(
        &mut self,
        start: usize,
        indent: usize,
        fence: u8,
        len: usize,
    ) -> usize {
        let bytes = self.text.as_bytes();
        let info_start = start + len + scan_ws(&bytes[start + len..]);
        let mut i = info_start + scan_nextline(&bytes[info_start..]);
        let info_end = i - scan_rev_while(&bytes[info_start..i], is_ascii_whitespace);
        let info = unescape(&self.text[info_start..info_end], self.tree.is_in_table());
        let info_id = self.allocations.alloc_string(info);
        self.tree
            .append(Item::new(start, 0, ItemBody::CodeBlock(Some(info_id))));
        self.tree.push();

        loop {
            let mut ls = LineStart::new(&bytes[i..]);
            if scan_containers(&self.tree, &mut ls, self.options) < self.tree.spine.len() {
                self.pop(i);
                return i;
            }
            ls.scan_space(indent);
            let mut close_ls = ls.clone();
            if !close_ls.scan_space(CODE_INDENT_COLUMNS - indent) {
                let ci = i + close_ls.index;
                if let Some(n) = scan_closing_code_fence(&bytes[ci..], fence, len) {
                    self.pop(ci + n);
                    return ci + n + scan_blank_line(&bytes[ci + n..]).unwrap_or(0);
                }
            }
            let rem = ls.spaces_remaining;
            i += ls.index;
            let next = i + scan_nextline(&bytes[i..]);
            self.append_raw_line(rem, i, next, false);
            i = next;
        }
    }

    fn append_raw_line(&mut self, rem: usize, start: usize, end: usize, is_html: bool) {
        if rem > 0 {
            let id = self.allocations.alloc_string("   "[..rem].into());
            self.tree
                .append(Item::new(start, start, ItemBody::SynthesizeText(id)));
        }
        let mut push = |s, e| {
            if is_html {
                self.tree.append(Item::new(s, e, ItemBody::Html));
            } else {
                self.tree.append_text(s, e);
            }
        };
        if end >= 2 && self.text.as_bytes()[end - 2] == b'\r' {
            push(start, end - 2);
            push(end - 1, end);
        } else {
            push(start, end);
        }
    }

    fn pop(&mut self, index: usize) {
        let cur = self.tree.pop().unwrap();
        self.tree[cur].item.end = index;
        if let ItemBody::List(true, _, _) = self.tree[cur].item.body {
            let mut item = self.tree[cur].child;
            while let Some(li) = item {
                let mut child = self.tree[li].child;
                while let Some(n) = child {
                    if self.tree[n].item.body == ItemBody::Tag(TagEnd::Paragraph) {
                        self.tree[n].item.body = ItemBody::TightParagraph;
                    }
                    child = self.tree[n].next;
                }
                item = self.tree[li].next;
            }
            self.begin_list_item = None;
        }
    }

    fn finish_list(&mut self, index: usize) {
        self.finish_empty_list_item();
        if self
            .tree
            .spine
            .last()
            .is_some_and(|&n| matches!(self.tree[n].item.body, ItemBody::List(..)))
        {
            self.pop(index);
        }
        if self.last_line_blank {
            if let Some(n) = self.tree.peek_grandparent()
                && let ItemBody::List(ref mut tight, _, _) = self.tree[n].item.body
            {
                *tight = false;
            }
            self.last_line_blank = false;
        }
    }

    fn finish_empty_list_item(&mut self) {
        if let Some(begin) = self.begin_list_item
            && self.last_line_blank
            && self
                .tree
                .spine
                .last()
                .is_some_and(|&n| matches!(self.tree[n].item.body, ItemBody::ListItem(_)))
        {
            self.pop(begin);
        }
        self.begin_list_item = None;
    }

    fn continue_list(&mut self, start: usize, marker: u8, start_num: u64) {
        self.finish_empty_list_item();
        if let Some(&n) = self.tree.spine.last() {
            if let ItemBody::List(ref mut tight, existing, _) = self.tree[n].item.body
                && existing == marker
            {
                if self.last_line_blank {
                    (*tight, self.last_line_blank) = (false, false);
                }
                return;
            }
            self.finish_list(start);
        }
        self.tree
            .append(Item::new(start, 0, ItemBody::List(true, marker, start_num)));
        self.tree.push();
        self.last_line_blank = false;
    }

    fn parse_atx_heading(&mut self, start: usize, level: HeadingLevel) -> usize {
        let heading = self.tree.append(Item::new(start, 0, ItemBody::Root));
        let mut i = start + level as usize;
        let bytes = self.text.as_bytes();
        if let Some(eol) = scan_eol(&bytes[i..]) {
            self.tree[heading].item =
                Item::new(start, i + eol, ItemBody::Tag(TagEnd::Heading(level)));
            return i + eol;
        }
        i += scan_ws(&bytes[i..]);
        let hstart = i;
        let hnode = self.tree.push();
        let (end, lb) = self.parse_line(i, TableParseMode::Disabled);
        if let Some(Item {
            start,
            end,
            body: ItemBody::HardBreak(true),
        }) = lb
        {
            self.tree.append_text(start, end);
        }
        self.tree[hnode].item.end = end;

        let mut empty = false;
        if let Some(cur) = self.tree.current {
            let text = &bytes[hstart..end];
            let mut limit = text
                .iter()
                .rposition(|&b| !matches!(b, b'\n' | b'\r' | b' '))
                .map_or(0, |p| p + 1);
            let closer = text[..limit]
                .iter()
                .rposition(|&b| b != b'#')
                .map_or(0, |p| p + 1);
            if closer == 0 {
                limit = 0;
            } else {
                let spaces = scan_rev_while(&text[..closer], |b| b == b' ');
                if spaces > 0 {
                    limit = closer - spaces;
                }
            }
            self.tree[cur].item.end = limit + hstart;
            empty = limit == 0;
        }
        if empty {
            self.tree.remove_node();
        } else {
            self.tree.pop();
        }
        self.tree[heading].item.body = ItemBody::Tag(TagEnd::Heading(level));
        end
    }

    fn parse_footnote(&mut self, start: usize) -> Option<usize> {
        let bytes = &self.text.as_bytes()[start..];
        if !bytes.starts_with(b"[^") {
            return None;
        }
        let (len, label) =
            scan_link_label_rest(&self.text[start + 2..], &|_| None, self.tree.is_in_table())?;
        let cursor = len + 2;
        if label.bytes().any(|b| b == b'\r' || b == b'\n') || bytes.get(cursor) != Some(&b':') {
            return None;
        }
        self.finish_list(start);
        if self
            .tree
            .spine
            .last()
            .is_some_and(|&n| matches!(self.tree[n].item.body, ItemBody::FootnoteDefinition(..)))
        {
            self.pop(start);
        }
        self.allocations.footnotes.insert(LinkLabel(label.clone()));
        let id = self.allocations.alloc_string(label);
        self.tree
            .append(Item::new(start, 0, ItemBody::FootnoteDefinition(id)));
        self.tree.push();
        Some(cursor + 1 + scan_ws(&bytes[cursor + 1..]))
    }

    fn parse_ref_def_total(
        &mut self,
        start: usize,
    ) -> Option<(usize, LinkLabel<'a>, (CowStr<'a>, CowStr<'a>))> {
        let bytes = &self.text.as_bytes()[start..];
        if bytes.first() != Some(&b'[') {
            return None;
        }
        let (len, label) = scan_link_label_rest(
            &self.text[start + 1..],
            &|b| Some(self.scan_continuation_line(b, Some(true), false)?.index),
            self.tree.is_in_table(),
        )?;
        let cursor = len + 1;
        if bytes.get(cursor) != Some(&b':') {
            return None;
        }
        let (def_len, def) = self.scan_ref_def(start + cursor + 1)?;
        Some((def_len + cursor + 1, LinkLabel(label), def))
    }

    fn scan_ref_space(&self, bytes: &[u8], mut i: usize) -> Option<(usize, usize)> {
        let mut nls = 0;
        loop {
            i += scan_ws(&bytes[i..]);
            let Some(eol) = scan_eol(&bytes[i..]) else {
                return Some((i, nls));
            };
            (i, nls) = (i + eol, nls + 1);
            if nls > 1 {
                return None;
            }
            i += self
                .scan_continuation_line(&bytes[i..], Some(false), false)?
                .index;
        }
    }

    fn scan_ref_def(&self, start: usize) -> Option<(usize, (CowStr<'a>, CowStr<'a>))> {
        let bytes = self.text.as_bytes();
        let (mut i, _) = self.scan_ref_space(bytes, start)?;
        let (dest_len, dest) =
            scan_link_destination(self.text, i, LINK_DESTINATION_PARENTHESES_MAX)?;
        if dest_len == 0 {
            return None;
        }
        i += dest_len;
        let backup = (
            i - start,
            (unescape(dest, self.tree.is_in_table()), "".into()),
        );
        let Some((new_i, mut nls)) = self.scan_ref_space(bytes, i) else {
            return Some(backup);
        };
        nls += usize::from(i == self.text.len());
        if new_i == i && nls == 0 {
            return None;
        }
        if nls > 1 {
            return Some(backup);
        }
        let title_res = scan_title(self.text, new_i, self.tree.is_in_table(), |b, pos| {
            let after_eol = pos + scan_eol(&b[pos..]).unwrap();
            let next = after_eol
                + self
                    .scan_continuation_line(&b[after_eol..], Some(false), true)?
                    .index;
            scan_blank_line(&b[next..]).is_none().then_some(Some(next))
        });
        if let Some((tlen, title)) = title_res
            && scan_blank_line(&bytes[new_i + tlen..]).is_some()
        {
            return Some((new_i + tlen - start, (backup.1.0, title)));
        }
        (nls > 0).then_some(backup)
    }

    fn scan_paragraph_interrupt(&self, bytes: &[u8], cur_container: bool) -> bool {
        if scan_paragraph_interrupt_no_table(
            bytes,
            cur_container,
            self.options.contains(Options::ENABLE_FOOTNOTES),
            &self.tree,
        ) {
            return true;
        }
        if !self.options.contains(Options::ENABLE_TABLES) || !bytes.starts_with(b"|") {
            return false;
        }
        let (mut pipes, mut next_line, mut esc, mut last_pipe) = (0, 0, false, 0);
        for (i, &b) in bytes.iter().enumerate() {
            match b {
                b'\\' => {
                    esc = true;
                    continue;
                }
                b'|' if !esc => (pipes, last_pipe) = (pipes + 1, i),
                b'\r' | b'\n' => {
                    next_line = i + scan_eol(&bytes[i..]).unwrap();
                    break;
                }
                _ => {}
            }
            esc = false;
        }
        next_line != 0
            && self
                .match_table_head(bytes, 0, next_line, pipes, last_pipe)
                .is_some()
    }
}

fn scan_paragraph_interrupt_no_table(
    bytes: &[u8],
    cur_container: bool,
    has_footnote: bool,
    tree: &Tree,
) -> bool {
    scan_eol(bytes).is_some()
        || scan_thematic_break(bytes).is_ok()
        || scan_atx_heading(bytes).is_some()
        || scan_code_fence(bytes).is_some()
        || bytes.first() == Some(&b'>')
        || {
            let mut ls = LineStart::new(bytes);
            ls.scan_list_marker(0).is_some_and(|(d, num, _)| {
                !cur_container
                    || tree.is_in_table()
                    || (matches!(d, b'*' | b'-' | b'+') || num == 1)
                        && scan_blank_line(&bytes[ls.index..]).is_none()
            })
        }
        || bytes.starts_with(b"<")
            && (get_html_end_tag(&bytes[1..]).is_some() || starts_html_block_type_6(&bytes[1..]))
        || has_footnote
            && bytes.starts_with(b"[^")
            && scan_link_label_rest(
                std::str::from_utf8(&bytes[2..]).unwrap(),
                &|_| None,
                tree.is_in_table(),
            )
            .is_some_and(|(len, _)| bytes.get(2 + len) == Some(&b':'))
}

fn delimiter_run_flags(
    text: &str,
    suffix: &str,
    run_len: usize,
    index: usize,
    mode: TableParseMode,
) -> (bool, bool) {
    let delim = suffix.as_bytes()[0];
    let next = suffix[run_len..].chars().next();
    let prev = (index > 0).then(|| text[..index].chars().last()).flatten();
    let pipe_before = mode == TableParseMode::Active
        && text.as_bytes()[..index].ends_with(b"|")
        && !text.as_bytes()[..index].ends_with(br"\|");

    let can_open = match next {
        None => false,
        Some(n) if n.is_whitespace() => false,
        Some(_) if index == 0 || pipe_before => true,
        Some('|') if mode == TableParseMode::Active => false,
        Some(n) if delim == b'*' && !is_punctuation(n) => true,
        Some(_) if delim == b'~' && run_len > 1 => true,
        Some(n) => {
            let p = prev.unwrap();
            (delim == b'~' && p == '~' && !is_punctuation(n))
                || p.is_whitespace()
                || (is_punctuation(p) && (delim != b'\'' || !matches!(p, ']' | ')')))
        }
    };
    let can_close = match prev {
        None => false,
        Some(p) if p.is_whitespace() => false,
        Some(p) => match next {
            None => true,
            Some(_) if pipe_before => false,
            Some('|') if mode == TableParseMode::Active => true,
            Some(_) if (delim == b'*' || (delim == b'~' && run_len > 1)) && !is_punctuation(p) => {
                true
            }
            Some(_) if delim == b'~' && p == '~' => true,
            Some(n) => n.is_whitespace() || is_punctuation(n),
        },
    };
    (can_open, can_close)
}

const fn special_bytes(options: Options) -> [bool; 256] {
    let mut table = [false; 256];
    let mut i = 0;
    while i < 11 {
        table[b"\n\r*_&\\[]<!`"[i] as usize] = true;
        i += 1;
    }
    table[b'|' as usize] = options.contains(Options::ENABLE_TABLES);
    table[b'~' as usize] = options.contains(Options::ENABLE_STRIKETHROUGH);
    let smart = options.contains(Options::ENABLE_SMART_PUNCTUATION);
    table[b'.' as usize] = smart;
    table[b'-' as usize] = smart;
    table[b'"' as usize] = smart;
    table[b'\'' as usize] = smart;
    table
}
