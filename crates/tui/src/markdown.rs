use super::highlight::{HighlightLines, HighlightState, ParseState};
use crate::commonmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use crate::ui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use crate::{
    format::{escape_terminal_controls, sanitize_terminal_text},
    theme::Theme,
    unicode,
};
use std::{ops::Range, sync::Arc};

const OPTIONS: Options = Options::ENABLE_TABLES
    .union(Options::ENABLE_FOOTNOTES)
    .union(Options::ENABLE_STRIKETHROUGH)
    .union(Options::ENABLE_TASKLISTS)
    .union(Options::ENABLE_SMART_PUNCTUATION)
    .union(Options::ENABLE_GFM);

#[derive(Default)]
pub struct Layout {
    pub lines: Vec<Line<'static>>,
    pub links: Vec<Vec<LinkSpan>>,
    pub sources: Vec<Option<Range<usize>>>,
}

#[derive(Clone)]
pub struct LinkSpan {
    pub destination: Arc<str>,
    pub start: u16,
    pub end: u16,
}

#[derive(Clone, Default)]
pub(crate) struct Highlights {
    blocks: Vec<HlBlock>,
}

impl Highlights {
    pub(crate) fn shrink_to_fit(&mut self) {
        self.blocks.shrink_to_fit();
        for b in &mut self.blocks {
            b.1.shrink_to_fit();
            b.2.shrink_to_fit();
        }
    }
}

type Resume = (usize, usize, HighlightState, ParseState);

#[derive(Clone)]
struct HlBlock(
    Option<String>,
    String,
    Vec<Vec<Span<'static>>>,
    Option<Resume>,
);

#[derive(Clone, Copy)]
pub(crate) struct Checkpoint {
    pub(crate) bytes: usize,
    pub(crate) lines: usize,
    pub(crate) blocks: usize,
}

const fn sty(c: Color, m: Modifier) -> Style {
    Style::new().fg(c).add_modifier(m)
}

fn u16_w(s: &str) -> u16 {
    u16::try_from(unicode::width(s)).unwrap_or(u16::MAX)
}

pub fn render(markdown: &str, width: u16, theme: &Theme) -> Layout {
    render_lines(
        markdown,
        0,
        0,
        width,
        theme,
        &mut Highlights::default(),
        false,
    )
    .0
}

pub fn render_chat(markdown: &str, width: u16, theme: &Theme) -> Layout {
    render_lines(
        markdown,
        0,
        0,
        width,
        theme,
        &mut Highlights::default(),
        true,
    )
    .0
}

pub(crate) fn render_from(
    md: &str,
    start: usize,
    blocks: usize,
    w: u16,
    theme: &Theme,
    hl: &mut Highlights,
) -> (Layout, Option<Checkpoint>) {
    render_lines(md, start, blocks, w, theme, hl, true)
}

pub fn sanitize(text: &str) -> String {
    escape_terminal_controls(text).into_owned()
}

pub fn wrap_plain(text: &str, width: u16, style: Style) -> Vec<Line<'static>> {
    wrap_plain_rows(text, width, style, false, |l, _| l)
}

pub fn wrap_plain_preserving_whitespace(
    text: &str,
    width: u16,
    style: Style,
) -> Vec<Line<'static>> {
    wrap_plain_rows(text, width, style, true, |l, _| l)
}

pub(crate) fn wrap_plain_rows<T>(
    text: &str,
    w: u16,
    style: Style,
    ws: bool,
    mut row: impl FnMut(Line<'static>, usize) -> T,
) -> Vec<T> {
    if w == 0 {
        return vec![row(Line::default(), 0)];
    }
    let s = sanitize_terminal_text(text);
    let out: Vec<T> = if crate::text::ascii_prefix(&s, true) == s.len() {
        crate::text::ascii_rows(&s, usize::from(w), true, ws)
            .into_iter()
            .map(|(r, i, _)| {
                row(
                    if r.is_empty() {
                        Line::default()
                    } else {
                        Line::from(Span::styled(s[r].to_owned(), style))
                    },
                    i,
                )
            })
            .collect()
    } else {
        wrap_core(&[(s.as_ref(), style, None)], w, true, ws)
            .into_iter()
            .map(|(l, _, i)| row(l, i))
            .collect()
    };
    if out.is_empty() {
        vec![row(Line::default(), 0)]
    } else {
        out
    }
}

pub fn wrap_spans(spans: &[Span<'static>], width: u16, prefer_words: bool) -> Vec<Line<'static>> {
    wrap_spans_with_whitespace(spans, width, prefer_words, false)
}

pub(crate) fn wrap_spans_with_whitespace(
    spans: &[Span<'_>],
    w: u16,
    words: bool,
    ws: bool,
) -> Vec<Line<'static>> {
    let p: Vec<_> = spans
        .iter()
        .map(|s| (s.content.as_ref(), s.style, None))
        .collect();
    wrap_core(&p, w, words, ws)
        .into_iter()
        .map(|(l, ..)| l)
        .collect()
}

pub(crate) fn self_contained(md: &str) -> bool {
    memchr::memmem::find(md.as_bytes(), b"[^").is_none()
        && !md.split_inclusive('\n').any(|l| {
            let s = l.trim_start_matches(|c: char| {
                matches!(c, ' ' | '\t' | '>' | '-' | '*' | '+' | '.' | ')') || c.is_ascii_digit()
            });
            s.starts_with('[') && (s.contains("]:") || l.ends_with('\n') && !s.contains(']'))
        })
}

pub(crate) fn truncate_graphemes(text: &str, width: u16) -> String {
    if crate::text::ascii_prefix(text, false) == text.len() {
        return text[..text.len().min(usize::from(width))].to_owned();
    }
    let (mut out, mut used) = (String::new(), 0_u16);
    for g in unicode::graphemes(text) {
        let w = u16_w(g);
        if used.saturating_add(w) > width {
            break;
        }
        out.push_str(g);
        used = used.saturating_add(w);
    }
    out
}

fn render_lines(
    markdown: &str,
    start: usize,
    blocks: usize,
    width: u16,
    theme: &Theme,
    hl: &mut Highlights,
    breaks: bool,
) -> (Layout, Option<Checkpoint>) {
    let text = &markdown[start..];
    let _span =
        nanocode_trace::info_span!("tui.markdown.render", width, text.bytes = text.len()).entered();
    if width == 0 {
        return (Layout::default(), None);
    }
    let mut r = Renderer {
        md: text,
        range: 0..0,
        width,
        theme,
        out: Layout::default(),
        cur: Vec::new(),
        styles: vec![Style::from(theme.text())],
        lists: Vec::new(),
        quotes: 0,
        links: Vec::new(),
        image: None,
        hl,
        block: blocks,
        continued: start > 0,
        breaks,
        hang: None,
    };
    let (mut depth, mut boundary) = (0_usize, None);
    let mut events = Parser::new_ext(text, OPTIONS).into_offset_iter();
    while let Some((event, range)) = events.next() {
        if depth == 0
            && matches!(event, Event::Start(_) | Event::Rule)
            && memchr::memchr(b'\n', &text.as_bytes()[range.start..]).is_some()
        {
            let line = text[..range.start].rfind('\n').map_or(0, |i| i + 1);
            boundary = Some(Checkpoint {
                bytes: start + line,
                lines: r.out.lines.len(),
                blocks: r.block,
            });
        }
        match event {
            Event::Start(Tag::CodeBlock(kind)) => {
                r.flush();
                r.code_block(kind, range, &mut events);
            }
            Event::Start(Tag::Table(_)) => {
                r.flush();
                r.table(range, &mut events);
            }
            ev => {
                depth = match ev {
                    Event::Start(_) => depth + 1,
                    Event::End(_) => depth - 1,
                    _ => depth,
                };
                r.range = range;
                r.event(ev);
            }
        }
    }
    r.flush();
    r.hl.blocks.truncate(r.block);
    while r.out.lines.last().is_some_and(|l| l.width() == 0) {
        r.out.lines.pop();
        r.out.links.pop();
        r.out.sources.pop();
    }
    for range in r.out.sources.iter_mut().flatten() {
        (range.start, range.end) = (range.start + start, range.end + start);
    }
    let boundary = boundary.filter(|b| b.lines > 0 && b.lines < r.out.lines.len());
    (r.out, boundary)
}

struct Renderer<'a> {
    md: &'a str,
    range: Range<usize>,
    width: u16,
    theme: &'a Theme,
    out: Layout,
    cur: Vec<(Span<'static>, Option<Arc<str>>, Option<Range<usize>>)>,
    styles: Vec<Style>,
    lists: Vec<(Option<u64>, usize)>,
    quotes: usize,
    links: Vec<(Arc<str>, String)>,
    image: Option<(Arc<str>, String)>,
    hl: &'a mut Highlights,
    block: usize,
    continued: bool,
    breaks: bool,
    hang: Option<usize>,
}

impl Renderer<'_> {
    fn style(&self) -> Style {
        self.styles.last().copied().unwrap_or_default()
    }
    fn push_style(&mut self, s: Style) {
        self.styles.push(self.style().patch(s));
    }
    fn pop_style(&mut self) {
        if self.styles.len() > 1 {
            self.styles.pop();
        }
    }
    fn emit(&mut self, s: Span<'static>) {
        self.cur.push((s, None, None));
    }
    fn quote_prefix(&mut self) {
        for _ in 0..self.quotes {
            self.emit(Span::styled("▌ ", self.theme.accent()));
        }
    }

    fn push(&mut self, line: Line<'static>, src: Option<Range<usize>>) {
        self.out.lines.push(line);
        self.out.links.push(Vec::new());
        self.out.sources.push(src);
    }

    fn blank(&mut self) {
        if !self
            .out
            .lines
            .last()
            .map_or(self.continued, |l| l.width() == 0)
        {
            self.push(Line::default(), None);
        }
    }

    fn push_dest(&mut self, dest: Arc<str>) {
        let span = Span::styled(
            format!(" ↗ {dest}"),
            sty(self.theme.accent(), Modifier::DIM),
        );
        self.cur.push((span, Some(dest), Some(self.range.clone())));
    }

    fn push_text(&mut self, text: &str, extra: Option<Style>, track: bool) {
        let text = sanitize(text);
        if let Some((_, label)) = &mut self.image {
            label.push_str(&text);
            return;
        }
        if track && let Some((_, label)) = self.links.last_mut() {
            label.push_str(&text);
        }
        if self.cur.is_empty() {
            self.quote_prefix();
        }
        let s = extra.map_or_else(|| self.style(), |e| self.style().patch(e));
        let link = self.links.last().map(|(d, _)| Arc::clone(d));
        self.cur
            .push((Span::styled(text, s), link, Some(self.range.clone())));
    }

    fn event(&mut self, event: Event<'_>) {
        let t = self.theme;
        match event {
            Event::Start(Tag::Paragraph) if self.cur.is_empty() => self.quote_prefix(),
            Event::Start(Tag::Heading { level, .. }) => {
                self.flush();
                let c = match level {
                    HeadingLevel::H1 => t.thinking_max(),
                    HeadingLevel::H2 => t.accent(),
                    HeadingLevel::H3 => t.thinking_medium(),
                    HeadingLevel::H4 => t.thinking_high(),
                    HeadingLevel::H5 => t.thinking_xhigh(),
                    HeadingLevel::H6 => t.muted(),
                };
                let s = sty(c, Modifier::BOLD);
                self.emit(Span::styled("▍ ", s));
                self.push_style(s);
            }
            Event::Start(tag @ (Tag::BlockQuote(_) | Tag::HtmlBlock)) => {
                self.flush();
                if matches!(tag, Tag::BlockQuote(_)) {
                    self.quotes = self.quotes.saturating_add(1);
                }
                self.push_style(t.muted().into());
            }
            Event::Start(Tag::List(start)) => {
                let digits = start.filter(|_| self.lists.is_empty()).map_or(0, |s| {
                    let (mut d, mut n) = (0_usize, 0_u64);
                    for ev in Parser::new_ext(&self.md[self.range.clone()], OPTIONS) {
                        match ev {
                            Event::Start(Tag::List(_)) => d += 1,
                            Event::End(TagEnd::List(_)) => d = d.saturating_sub(1),
                            Event::Start(Tag::Item) if d == 1 => n += 1,
                            _ => {}
                        }
                    }
                    s.saturating_add(n.saturating_sub(1)).to_string().len()
                });
                self.lists.push((start, digits));
            }
            Event::Start(Tag::Item) => {
                self.flush();
                self.quote_prefix();
                self.emit(Span::raw("  ".repeat(self.lists.len().saturating_sub(1))));
                let m = match self.lists.last_mut() {
                    Some((Some(n), d)) => {
                        let s = format!("{n:>d$}. ");
                        *n = n.saturating_add(1);
                        s
                    }
                    _ => "• ".to_owned(),
                };
                self.emit(Span::styled(m, t.accent()));
                self.hang = Some(self.cur.len());
            }
            Event::Start(Tag::Emphasis) => {
                self.push_style(Style::new().add_modifier(Modifier::ITALIC))
            }
            Event::Start(Tag::Strong) => self.push_style(Style::new().add_modifier(Modifier::BOLD)),
            Event::Start(Tag::Strikethrough) => {
                self.push_style(sty(t.muted(), Modifier::CROSSED_OUT))
            }
            Event::Start(Tag::Link { dest_url, .. }) => {
                self.links
                    .push((Arc::from(sanitize(&dest_url)), String::new()));
                self.push_style(sty(t.accent(), Modifier::UNDERLINED));
            }
            Event::Start(Tag::Image { dest_url, .. }) => {
                self.image = Some((Arc::from(sanitize(&dest_url)), String::new()))
            }
            Event::Start(Tag::FootnoteDefinition(l)) => {
                self.flush();
                self.emit(Span::styled(
                    format!("[{}] ", sanitize(&l)),
                    t.thinking_medium(),
                ));
            }
            Event::End(
                tag @ (TagEnd::Paragraph
                | TagEnd::Heading(_)
                | TagEnd::BlockQuote(_)
                | TagEnd::FootnoteDefinition
                | TagEnd::HtmlBlock),
            ) => {
                if matches!(tag, TagEnd::BlockQuote(_)) {
                    self.quotes = self.quotes.saturating_sub(1);
                }
                if !matches!(tag, TagEnd::Paragraph) {
                    self.pop_style();
                }
                self.flush();
                self.blank();
            }
            Event::End(TagEnd::List(_)) => {
                self.lists.pop();
                if self.lists.is_empty() {
                    self.blank();
                }
            }
            Event::End(TagEnd::Item) => self.flush(),
            Event::End(TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough) => {
                self.pop_style()
            }
            Event::End(TagEnd::Link) => {
                self.pop_style();
                if let Some((dest, label)) = self.links.pop()
                    && label.trim() != dest.as_ref()
                {
                    self.push_dest(dest);
                }
            }
            Event::End(TagEnd::Image) => {
                if let Some((dest, label)) = self.image.take() {
                    if self.cur.is_empty() {
                        self.quote_prefix();
                    }
                    let label = if label.is_empty() {
                        dest.to_string()
                    } else {
                        label
                    };
                    let show = label.trim() != dest.as_ref();
                    let span = Span::styled(label, sty(t.accent(), Modifier::UNDERLINED));
                    self.cur
                        .push((span, Some(Arc::clone(&dest)), Some(self.range.clone())));
                    if show {
                        self.push_dest(dest);
                    }
                }
            }
            Event::Text(text) => self.push_text(&text, None, true),
            Event::Code(c) => self.push_text(
                &c,
                Some(Style::from(t.code_text()).bg(t.code_background())),
                false,
            ),
            Event::Html(h) | Event::InlineHtml(h) => {
                self.push_text(&h, Some(t.muted().into()), false)
            }
            Event::FootnoteReference(r) => self.push_text(
                &format!("[{}]", sanitize(&r)),
                Some(t.thinking_medium().into()),
                false,
            ),
            Event::SoftBreak if !self.breaks => self.push_text(" ", None, true),
            Event::SoftBreak | Event::HardBreak => self.flush(),
            Event::Rule => {
                self.flush();
                self.push(
                    Line::from(Span::styled("─".repeat(usize::from(self.width)), t.muted())),
                    Some(self.range.clone()),
                );
                self.blank();
            }
            Event::TaskListMarker(ok) => self.push_text(
                if ok { "✓ " } else { "□ " },
                Some(if ok { t.thinking_medium() } else { t.muted() }.into()),
                false,
            ),
            Event::Start(_) | Event::End(_) => {}
        }
    }

    fn code_block<'e>(
        &mut self,
        kind: CodeBlockKind<'_>,
        range: Range<usize>,
        events: &mut impl Iterator<Item = (Event<'e>, Range<usize>)>,
    ) {
        let fenced = matches!(kind, CodeBlockKind::Fenced(_));
        let lang = match kind {
            CodeBlockKind::Fenced(l) if !l.is_empty() => Some(sanitize(&l)),
            _ => None,
        };
        let mut code = String::new();
        for (ev, _) in events.by_ref() {
            match ev {
                Event::End(TagEnd::CodeBlock) => break,
                Event::Text(t) | Event::Code(t) => code.push_str(&sanitize(&t)),
                Event::SoftBreak | Event::HardBreak => code.push('\n'),
                _ => {}
            }
        }
        if lang.as_deref().is_some_and(|l| {
            let t = l.split_ascii_whitespace().next().unwrap_or_default();
            t.eq_ignore_ascii_case("diff") || t.eq_ignore_ascii_case("patch")
        }) {
            for line in super::diff::render(&code, self.width, self.theme) {
                self.push(line, Some(range.clone()));
            }
            self.blank();
            return;
        }
        let (mut rows, mut s, end) = (
            Vec::new(),
            self.md[..range.start].rfind('\n').map_or(0, |i| i + 1),
            range.end.min(self.md.len()),
        );
        while s < end {
            let e = memchr::memchr(b'\n', &self.md.as_bytes()[s..end]).map_or(end, |o| s + o);
            rows.push(s..e);
            s = e + 1;
        }
        let (content, first, block) = (
            code.split_terminator('\n').count(),
            usize::from(fenced),
            self.highlight(code, lang.as_deref()),
        );
        let (border, narrow, rw) = (
            Style::from(self.theme.border()),
            self.width < 6,
            &[self.width.saturating_sub(2)],
        );
        if !narrow {
            let hdr = match lang.as_deref() {
                None => table_rule('╭', "─", '╮', rw, border),
                Some(l) => {
                    let l = truncate_graphemes(l, self.width.saturating_sub(5));
                    let fill = self.width.saturating_sub(u16_w(&l).saturating_add(5));
                    Line::from(vec![
                        Span::styled("╭─ ", border),
                        Span::styled(l, sty(self.theme.accent(), Modifier::BOLD)),
                        Span::styled(format!(" {}╮", "─".repeat(usize::from(fill))), border),
                    ])
                }
            };
            self.push(hdr, fenced.then(|| rows.first().cloned()).flatten());
        }
        let cw = self.width.saturating_sub(4).max(1);
        let ww = if narrow {
            self.width.saturating_sub(2)
        } else {
            cw.saturating_sub(2)
        }
        .max(1);
        for line in 0..self.hl.blocks[block].2.len() {
            let src = (line < content)
                .then(|| rows.get(first + line).cloned())
                .flatten();
            for (idx, mut spans) in super::highlight::wrap_spans(&self.hl.blocks[block].2[line], ww)
                .into_iter()
                .enumerate()
            {
                let mut body = Vec::with_capacity(spans.len() + 3);
                if narrow {
                    body.push(Span::styled("┃ ", border));
                    body.extend(spans);
                } else {
                    if idx > 0 {
                        spans.insert(0, Span::styled("↪ ", self.theme.muted()));
                    }
                    let pad = usize::from(cw).saturating_sub(spans.iter().map(Span::width).sum());
                    body.push(Span::styled("│ ", border));
                    body.extend(spans);
                    body.extend([Span::raw(" ".repeat(pad)), Span::styled(" │", border)]);
                }
                self.push(Line::from(body), src.clone());
            }
        }
        if !narrow {
            self.push(
                table_rule('╰', "─", '╯', rw, border),
                fenced.then(|| rows.get(first + content).cloned()).flatten(),
            );
        }
        self.blank();
    }

    fn highlight(&mut self, code: String, lang: Option<&str>) -> usize {
        let block = self.block;
        self.block += 1;
        let cached = self
            .hl
            .blocks
            .get_mut(block)
            .filter(|c| c.0.as_deref() == lang);
        if cached.as_ref().is_some_and(|c| c.1 == code) {
            return block;
        }
        let (assets, theme, src) = (
            super::highlight::assets(),
            super::highlight::theme(),
            code.trim_end_matches('\n'),
        );
        let resumed = cached.and_then(|c| {
            let (off, n, hl, parse) = c.3.take()?;
            (src.len() > off && src.as_bytes()[..off] == c.1.as_bytes()[..off]).then(|| {
                let mut lines = std::mem::take(&mut c.2);
                lines.truncate(n);
                (lines, off, HighlightLines::from_state(theme, hl, parse))
            })
        });
        let (mut lines, offset, mut hl) = resumed.unwrap_or_else(|| {
            let syn = lang.map_or_else(
                || assets.syntaxes.find_syntax_plain_text(),
                |l| super::highlight::syntax_for_token(&assets.syntaxes, l),
            );
            (Vec::new(), 0, HighlightLines::new(syn, theme))
        });
        let (complete, last) = src[offset..]
            .rsplit_once('\n')
            .unwrap_or(("", &src[offset..]));
        let tail = src.len() - last.len();
        if offset < tail {
            for s in complete.split('\n') {
                lines.push(super::highlight::line(&mut hl, s, &assets.syntaxes));
            }
        }
        let (hs, ps) = hl.state();
        let resume = (tail, lines.len(), hs.clone(), ps.clone());
        let mut hl = HighlightLines::from_state(theme, hs, ps);
        lines.push(super::highlight::line(&mut hl, last, &assets.syntaxes));
        let item = HlBlock(lang.map(str::to_owned), code, lines, Some(resume));
        if let Some(slot) = self.hl.blocks.get_mut(block) {
            *slot = item;
        } else {
            self.hl.blocks.push(item);
        }
        block
    }

    fn table<'e>(
        &mut self,
        range: Range<usize>,
        events: &mut impl Iterator<Item = (Event<'e>, Range<usize>)>,
    ) {
        let (mut rows, mut row, mut cell) = (Vec::<Vec<String>>::new(), Vec::new(), String::new());
        let (mut in_cell, mut headers, mut in_head) = (false, 0_usize, false);
        for (ev, _) in events.by_ref() {
            match ev {
                Event::Start(Tag::TableHead) => in_head = true,
                Event::End(TagEnd::TableHead) => {
                    if !row.is_empty() {
                        rows.push(std::mem::take(&mut row));
                        headers += 1;
                    }
                    in_head = false;
                }
                Event::Start(Tag::TableCell) => {
                    cell.clear();
                    in_cell = true;
                }
                Event::End(TagEnd::TableCell) => {
                    row.push(cell.trim().to_owned());
                    in_cell = false;
                }
                Event::End(TagEnd::TableRow) => {
                    headers += usize::from(in_head);
                    rows.push(std::mem::take(&mut row));
                }
                Event::End(TagEnd::Table) => break,
                Event::Text(t) | Event::Code(t) if in_cell => cell.push_str(&sanitize(&t)),
                Event::SoftBreak | Event::HardBreak if in_cell => cell.push(' '),
                _ => {}
            }
        }
        for line in render_table(&rows, headers, self.width, self.theme) {
            self.push(line, Some(range.clone()));
        }
        self.blank();
    }

    fn flush(&mut self) {
        if self.cur.is_empty() {
            return;
        }
        let source = self
            .cur
            .iter()
            .filter_map(|(_, _, s)| s.clone())
            .reduce(|l, r| l.start.min(r.start)..l.end.max(r.end));
        let hang = self
            .hang
            .take()
            .filter(|&c| c < self.cur.len())
            .unwrap_or(0);
        let lead: Vec<_> = self.cur[..hang].iter().map(|(s, _, _)| s.clone()).collect();
        let (hang, lead, indent) = match u16::try_from(lead.iter().map(Span::width).sum::<usize>())
        {
            Ok(i) if i < self.width => (hang, lead, i),
            _ => (0, Vec::new(), 0),
        };
        let pieces: Vec<_> = self.cur[hang..]
            .iter()
            .map(|(s, l, _)| (s.content.as_ref(), s.style, l.as_ref()))
            .collect();
        let blank = Span::raw(" ".repeat(usize::from(indent)));
        for (i, (line, mut links, _)) in wrap_core(&pieces, self.width - indent, true, false)
            .into_iter()
            .enumerate()
        {
            let mut spans = if i == 0 {
                lead.clone()
            } else if indent > 0 {
                vec![blank.clone()]
            } else {
                Vec::new()
            };
            spans.extend(line.spans);
            for l in &mut links {
                (l.start, l.end) = (l.start.saturating_add(indent), l.end.saturating_add(indent));
            }
            self.out.lines.push(Line::from(spans).style(line.style));
            self.out.links.push(links);
            self.out.sources.push(source.clone());
        }
        self.cur.clear();
    }
}

fn wrap_core<'a>(
    spans: &[(&'a str, Style, Option<&'a Arc<str>>)],
    width: u16,
    words: bool,
    ws: bool,
) -> Vec<(Line<'static>, Vec<LinkSpan>, usize)> {
    if width == 0 {
        return Vec::new();
    }
    let gs: Vec<_> = spans
        .iter()
        .filter(|(t, _, _)| !t.is_empty())
        .flat_map(|&(c, style, link)| {
            unicode::graphemes(c).map(move |t| {
                let w = if matches!(t.as_bytes(), [b' '..=b'~']) {
                    1
                } else {
                    u16_w(t)
                };
                (t, style, link, w, t.chars().all(char::is_whitespace))
            })
        })
        .collect();
    let mut lines = Vec::new();
    for (li, seg) in gs.split(|g| g.0 == "\n").enumerate() {
        if seg.is_empty() {
            lines.push((Line::default(), Vec::new(), li));
            continue;
        }
        let mut start = 0;
        while start < seg.len() {
            if ws && start > 0 && seg[start].0 == " " {
                start += 1;
            } else if !ws {
                while start < seg.len() && seg[start].4 {
                    start += 1;
                }
            }
            if start == seg.len() {
                break;
            }
            let (mut end, mut used, mut brk) = (start, 0_u16, None);
            let first = seg[start..]
                .iter()
                .position(|g| !g.4)
                .map_or(start, |o| start + o);
            while end < seg.len() {
                let next = used.saturating_add(seg[end].3);
                if next > width && end > start {
                    break;
                }
                if seg[end].4 && (!ws || end > first) {
                    brk = Some(end);
                }
                (used, end) = (next, end + 1);
                if used >= width {
                    break;
                }
            }
            let split = if words && end < seg.len() {
                brk.filter(|&i| i > start).unwrap_or(end)
            } else {
                end
            };
            let slice = &seg[start..split];
            let n = if ws {
                slice.len()
            } else {
                slice.iter().rposition(|g| !g.4).map_or(0, |i| i + 1)
            };
            let (mut out, mut links, mut col) =
                (Vec::<Span<'static>>::new(), Vec::<LinkSpan>::new(), 0_u16);
            for &(t, style, link, w, _) in &slice[..n] {
                if let Some(last) = out.last_mut()
                    && last.style == style
                {
                    last.content.to_mut().push_str(t);
                } else {
                    out.push(Span::styled(t.to_owned(), style));
                }
                if let Some(d) = link
                    && w > 0
                {
                    let e = col.saturating_add(w);
                    if let Some(last) = links.last_mut()
                        && last.destination == *d
                        && last.end == col
                    {
                        last.end = e;
                    } else {
                        links.push(LinkSpan {
                            destination: Arc::clone(d),
                            start: col,
                            end: e,
                        });
                    }
                }
                col = col.saturating_add(w);
            }
            lines.push((Line::from(out), links, li));
            start = split.max(start + 1);
        }
    }
    lines
}

fn table_rule(l: char, m: &str, r: char, widths: &[u16], style: Style) -> Line<'static> {
    let mid = widths
        .iter()
        .map(|&w| "─".repeat(usize::from(w)))
        .collect::<Vec<_>>()
        .join(m);
    Line::from(Span::styled(format!("{l}{mid}{r}"), style))
}

fn render_table(
    rows: &[Vec<String>],
    header_rows: usize,
    width: u16,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    if cols == 0 || width < 4 {
        return Vec::new();
    }
    let border = Style::from(theme.border());
    let avail = width.saturating_sub(u16::try_from(cols + 1).unwrap_or(u16::MAX));
    let stacked = avail < u16::try_from(cols.saturating_mul(3)).unwrap_or(u16::MAX);
    let (grid, widths, hrows, pad_side) = if stacked {
        let Some(headers) = rows.first() else {
            return Vec::new();
        };
        let g: Vec<Vec<String>> = rows
            .iter()
            .skip(header_rows.max(1))
            .map(|r| {
                vec![
                    r.iter()
                        .enumerate()
                        .map(|(c, v)| {
                            format!("{}: {v}", headers.get(c).map_or("Value", String::as_str))
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                ]
            })
            .collect();
        (g, vec![width.saturating_sub(4).max(1)], 0, " ")
    } else {
        let mut widths = vec![3_u16; cols];
        for row in rows {
            for (c, cell) in row.iter().enumerate() {
                widths[c] = widths[c].max(u16_w(cell));
            }
        }
        while widths.iter().copied().sum::<u16>() > avail {
            let Some(w) = widths.iter_mut().max().filter(|w| **w > 3) else {
                break;
            };
            *w -= 1;
        }
        (rows.to_vec(), widths, header_rows, "")
    };
    let rule_w: Vec<u16> = widths.iter().map(|&w| w + u16::from(stacked) * 2).collect();
    let mut lines = vec![table_rule('╭', "┬", '╮', &rule_w, border)];
    for (ri, row) in grid.iter().enumerate() {
        let style = if ri < hrows {
            sty(theme.accent(), Modifier::BOLD)
        } else {
            theme.text().into()
        };
        let wrapped: Vec<Vec<String>> = widths
            .iter()
            .enumerate()
            .map(|(c, &w)| {
                let text = row.get(c).map_or("", String::as_str);
                let out: Vec<_> =
                    wrap_core(&[(text, Style::default(), None)], w, !stacked, stacked)
                        .into_iter()
                        .map(|(l, ..)| {
                            l.spans
                                .into_iter()
                                .map(|s| s.content)
                                .collect::<String>()
                                .trim_end()
                                .to_owned()
                        })
                        .collect();
                if out.is_empty() {
                    vec![String::new()]
                } else {
                    out
                }
            })
            .collect();
        for li in 0..wrapped.iter().map(Vec::len).max().unwrap_or(1) {
            let mut spans = vec![Span::styled(format!("│{pad_side}"), border)];
            for (c, &w) in widths.iter().enumerate() {
                let t = wrapped[c].get(li).map_or("", String::as_str);
                let pad = usize::from(w).saturating_sub(unicode::width(t));
                let sep = if c + 1 == widths.len() {
                    format!("{pad_side}│")
                } else {
                    "│".to_owned()
                };
                spans.extend([
                    Span::styled(format!("{t}{}", " ".repeat(pad)), style),
                    Span::styled(sep, border),
                ]);
            }
            lines.push(Line::from(spans));
        }
        if ri + 1 < grid.len() {
            lines.push(table_rule('├', "┼", '┤', &rule_w, border));
        }
    }
    lines.push(table_rule('╰', "┴", '╯', &rule_w, border));
    lines
}
