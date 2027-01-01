use std::{
    borrow::Cow,
    ops::Range,
    rc::Rc,
    time::{Duration, Instant},
};

use crate::highlight::HighlightLines;
use crate::ui::{
    buffer::{Buffer, symbol_width},
    layout::{Alignment, Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};
use crate::{
    beautify::beautify,
    diff,
    format::{
        escape_terminal_controls as esc, escape_terminal_controls_inline as esc_inline,
        format_duration, sanitize_terminal_text, strip_terminal_controls,
    },
    highlight, markdown,
    spinner::{SPINNER_SLOT, elapsed_label, elapsed_label_deadline},
    theme::Theme,
    unicode,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
    Yielded,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DisplayMode {
    #[default]
    Collapsed,
    Beautified,
    Raw,
}

impl DisplayMode {
    pub const fn next(self) -> Self {
        match self {
            Self::Collapsed => Self::Beautified,
            Self::Beautified => Self::Raw,
            Self::Raw => Self::Collapsed,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Collapsed => "collapsed",
            Self::Beautified => "beautified",
            Self::Raw => "raw",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolBody {
    Text,
    Code,
    Diff,
}

#[derive(Clone, Debug)]
pub struct ToolCell {
    pub call_id: String,
    pub name: String,
    pub title: String,
    pub input: String,
    pub input_body: ToolBody,
    pub output: String,
    pub output_body: ToolBody,
    pub status: ToolStatus,
    pub duration: Option<Duration>,
    pub started_at: Instant,
    pub depth: usize,
    pub raw_output: String,
    pub language: String,
    pub exit_code: Option<i64>,
    pub details: Vec<String>,
    pub children: Vec<Self>,
    pub files: Vec<String>,
    pub output_preview: bool,
}

impl ToolCell {
    pub fn new(call_id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            call_id: call_id.into(),
            name: name.into(),
            title: String::new(),
            input: String::new(),
            input_body: ToolBody::Text,
            output: String::new(),
            output_body: ToolBody::Text,
            status: ToolStatus::Running,
            duration: None,
            started_at: Instant::now(),
            depth: 0,
            raw_output: String::new(),
            language: String::new(),
            exit_code: None,
            details: Vec::new(),
            children: Vec::new(),
            files: Vec::new(),
            output_preview: true,
        }
    }

    pub fn find_mut(&mut self, call_id: &str) -> Option<&mut Self> {
        if self.call_id == call_id {
            Some(self)
        } else {
            self.children.iter_mut().find_map(|c| c.find_mut(call_id))
        }
    }

    pub fn contains(&self, call_id: &str) -> bool {
        self.call_id == call_id || self.children.iter().any(|c| c.contains(call_id))
    }

    fn running(&self) -> bool {
        self.status == ToolStatus::Running || self.children.iter().any(Self::running)
    }

    fn finish_running(&mut self, status: ToolStatus) {
        if self.status == ToolStatus::Running {
            self.status = status;
        }
        for c in &mut self.children {
            c.finish_running(status);
        }
    }

    fn unsuccessful(&self) -> bool {
        self.status == ToolStatus::Failed || self.exit_code.is_some_and(|c| c != 0)
    }
}

#[derive(Clone, Debug)]
pub struct Said {
    pub header: Option<Line<'static>>,
    pub text: String,
    pub bar: Option<Color>,
    pub band: bool,
}

#[derive(Clone, Debug)]
pub enum CellKind {
    User(String),
    Said(Said),
    Assistant(String),
    Reasoning(String),
    Tool(ToolCell),
    Notice(NoticeLevel, String),
    Btw {
        question: String,
        answer: String,
        done: bool,
    },
    Summary(String),
}

#[derive(Clone, Copy, Debug)]
pub struct TranscriptPolicy {
    pub collapsed_preview_lines: usize,
    pub collapsed_diff_lines: usize,
}

type CacheKey = (u16, u64, DisplayMode, bool, bool, bool, u64);
type Point = (usize, usize);
type Source = (Part, Extent);
type Row = (Line<'static>, Option<Source>);
type Selection = (Point, Option<Point>, Option<u16>);

const fn sty(c: Color, m: Modifier) -> Style {
    Style::new().fg(c).add_modifier(m)
}
fn sel_bounds(s: Selection) -> Option<(Point, Point)> {
    s.1.map(|h| (h.min(s.0), h.max(s.0)))
}
fn meta(s: impl std::fmt::Display, st: Style) -> Span<'static> {
    Span::styled(format!(" · {s}"), st)
}

struct Cell(CellKind, u64, bool, bool);
struct Stable(Rc<Output>, usize, usize, usize);
struct Layout(
    CacheKey,
    usize,
    Option<Rows>,
    markdown::Highlights,
    Option<Stable>,
);
#[derive(Clone)]
struct Rows(Rc<Output>, Rc<Output>);

impl Layout {
    fn release(&mut self, live: bool) {
        if !live {
            self.4 = None;
        }
        if self.2.take().is_some() {
            self.3.shrink_to_fit();
        }
    }
}

impl Rows {
    fn len(&self) -> usize {
        self.0.lines.len() + self.1.lines.len()
    }
    fn part(&self, r: usize) -> (&Output, usize) {
        r.checked_sub(self.0.lines.len())
            .map_or((&self.0, r), |i| (&self.1, i))
    }
    fn line(&self, r: usize) -> &Line<'static> {
        let (p, i) = self.part(r);
        &p.lines[i]
    }
    fn src(&self, r: usize) -> Option<&Source> {
        let (p, i) = self.part(r);
        p.sources.get(i).and_then(Option::as_ref)
    }

    fn animated(&self, row: usize, spinner: &str) -> Line<'static> {
        let (p, r) = self.part(row);
        let mut line = p.lines[r].clone();
        for &(_, s) in p.spinners.iter().filter(|(row, _)| *row == r) {
            line.spans[s].content = Cow::Owned(spinner.to_owned());
        }
        for &(_, s, st) in p.clocks.iter().filter(|(row, ..)| *row == r) {
            line.spans[s].content = Cow::Owned(format!(
                " · {}",
                elapsed_label(Instant::now().saturating_duration_since(st))
            ));
        }
        line
    }
}

#[derive(Clone, Default)]
struct Output {
    lines: Vec<Line<'static>>,
    sources: Vec<Option<Source>>,
    spinners: Vec<(usize, usize)>,
    clocks: Vec<(usize, usize, Instant)>,
    links: Vec<(usize, markdown::LinkSpan)>,
}

impl Output {
    fn push(&mut self, line: Line<'static>, source: Option<Source>) {
        let row = self.lines.len();
        for (i, s) in line.spans.iter().enumerate() {
            if s.content == SPINNER_SLOT {
                self.spinners.push((row, i));
            }
        }
        self.lines.push(line);
        self.sources.push(source);
    }

    fn push_linked(
        &mut self,
        line: Line<'static>,
        prefix: Span<'static>,
        src: Option<Source>,
        mut links: Vec<markdown::LinkSpan>,
        finish: impl FnOnce(Line<'static>) -> Line<'static>,
    ) {
        let (shift, row) = (symbol_width(&prefix.content), self.lines.len());
        for l in &mut links {
            (l.start, l.end) = (l.start.saturating_add(shift), l.end.saturating_add(shift));
        }
        self.links.extend(links.into_iter().map(|l| (row, l)));
        self.push(finish(prefixed(line, prefix)), src);
    }

    fn prefixed(&mut self, body: Vec<Row>, first: Span<'static>, rest: Span<'static>) {
        for (i, (l, s)) in body.into_iter().enumerate() {
            self.push(
                prefixed(l, if i == 0 { first.clone() } else { rest.clone() }),
                s,
            );
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Part {
    Text,
    Question,
    Header(usize),
    Input(usize),
    Output(usize),
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Extent {
    Whole,
    Bytes(Range<usize>),
    Line(usize),
}

const fn whole(part: Part) -> Option<Source> {
    Some((part, Extent::Whole))
}

pub struct Transcript {
    cells: Vec<Cell>,
    cache: Vec<Option<Layout>>,
    revision: u64,
    scroll: usize,
    mode: DisplayMode,
    reasoning: bool,
    quiet: bool,
    policy: TranscriptPolicy,
    last_height: usize,
    last_total: Option<usize>,
    last_width: u16,
    theme: Option<Theme>,
    anchor: Option<(usize, usize)>,
    area: Rect,
    screen: Vec<Point>,
    selection: Option<Selection>,
    spinner_cells: Vec<Position>,
    clock_deadline: Option<Instant>,
    scrollback: Option<Point>,
    scrolled: Vec<Line<'static>>,
}

impl Transcript {
    pub const fn new(policy: TranscriptPolicy) -> Self {
        Self {
            cells: Vec::new(),
            cache: Vec::new(),
            revision: 0,
            scroll: 0,
            mode: DisplayMode::Collapsed,
            reasoning: true,
            quiet: false,
            policy,
            last_height: 0,
            last_total: None,
            last_width: 0,
            theme: None,
            anchor: None,
            area: Rect::ZERO,
            screen: Vec::new(),
            selection: None,
            spinner_cells: Vec::new(),
            clock_deadline: None,
            scrollback: None,
            scrolled: Vec::new(),
        }
    }

    pub const fn len(&self) -> usize {
        self.cells.len()
    }
    pub const fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }
    pub const fn keep_scrollback(&mut self) {
        self.scrollback = Some((0, 0));
    }
    pub fn take_scrollback(&mut self) -> Vec<Line<'static>> {
        std::mem::take(&mut self.scrolled)
    }
    pub fn release_scrollback(&mut self) -> Vec<Line<'static>> {
        self.scroll_off((self.cells.len(), 0), " ");
        self.take_scrollback()
    }
    pub fn skip_scrollback(&mut self) {
        let e = (self.cells.len(), 0);
        self.scrollback = self.scrollback.map(|_| e);
    }
    pub fn push(&mut self, kind: CellKind) -> usize {
        self.push_cell(kind, false)
    }
    pub fn push_detail(&mut self, text: String) -> usize {
        self.push_cell(CellKind::Notice(NoticeLevel::Info, text), true)
    }
    pub fn get(&self, index: usize) -> Option<&CellKind> {
        self.cells.get(index).map(|c| &c.0)
    }
    pub fn last(&self) -> Option<(usize, &CellKind)> {
        self.cells.last().map(|c| (self.cells.len() - 1, &c.0))
    }
    pub fn invalidate(&mut self) {
        self.cache.iter_mut().for_each(|e| *e = None);
    }
    pub const fn expanded(&self) -> bool {
        !matches!(self.mode, DisplayMode::Collapsed)
    }
    pub const fn toggle_expanded(&mut self) {
        self.set_mode(if self.expanded() {
            DisplayMode::Collapsed
        } else {
            DisplayMode::Beautified
        });
    }
    pub const fn mode(&self) -> DisplayMode {
        self.mode
    }
    pub const fn set_mode(&mut self, mode: DisplayMode) {
        self.mode = mode;
        self.last_total = None;
    }
    pub const fn cycle_mode(&mut self) -> DisplayMode {
        self.set_mode(self.mode.next());
        self.mode
    }
    pub const fn shows_reasoning(&self) -> bool {
        self.reasoning
    }
    pub const fn toggle_reasoning(&mut self) {
        self.reasoning = !self.reasoning;
        self.last_total = None;
    }
    pub const fn is_quiet(&self) -> bool {
        self.quiet
    }
    pub const fn set_quiet(&mut self, quiet: bool) {
        self.quiet = quiet;
        self.last_total = None;
    }
    pub const fn is_following(&self) -> bool {
        self.scroll == 0
    }
    pub const fn scroll_offset(&self) -> usize {
        self.scroll
    }
    pub const fn scroll_to_bottom(&mut self) {
        self.scroll = 0;
    }
    pub const fn page(&self) -> usize {
        if self.last_height > 2 {
            self.last_height - 2
        } else {
            1
        }
    }
    pub const fn select_cancel(&mut self) {
        self.selection = None;
    }
    pub fn spinner_cells(&self) -> &[Position] {
        &self.spinner_cells
    }
    pub const fn clock_deadline(&self) -> Option<Instant> {
        self.clock_deadline
    }

    fn with_theme<T>(&mut self, f: impl FnOnce(&mut Self, &Theme) -> T) -> Option<T> {
        let th = self.theme.take()?;
        let out = f(self, &th);
        self.theme = Some(th);
        Some(out)
    }

    fn scroll_off(&mut self, to: Point, spinner: &str) {
        let Some(from) = self.scrollback.filter(|f| *f < to) else {
            return;
        };
        let ok = self.with_theme(|t, th| {
            for i in from.0..t.cells.len().min(to.0 + 1) {
                if !t.joined(i) && !t.hidden(i) {
                    let rows = t.layout(i, t.last_width, th);
                    let (s, e) = (
                        if i == from.0 { from.1 } else { 0 },
                        if i == to.0 { to.1 } else { rows.len() },
                    );
                    t.scrolled.extend((s..e).map(|r| rows.animated(r, spinner)));
                }
            }
        });
        if ok.is_some() {
            self.scrollback = Some(to);
        }
    }

    pub fn clear(&mut self) {
        self.scroll_off((self.cells.len(), 0), " ");
        self.scrollback = self.scrollback.map(|_| (0, 0));
        self.cells.clear();
        self.cache.clear();
        self.screen.clear();
        (self.scroll, self.last_total, self.anchor, self.selection) = (0, None, None, None);
    }

    fn push_cell(&mut self, kind: CellKind, detail: bool) -> usize {
        self.revision += 1;
        self.cells.push(Cell(kind, self.revision, false, detail));
        self.cache.push(None);
        self.last_total = None;
        self.cells.len() - 1
    }

    pub fn update(&mut self, index: usize, change: impl FnOnce(&mut CellKind)) -> bool {
        let Some(c) = self.cells.get_mut(index) else {
            return false;
        };
        change(&mut c.0);
        self.revision += 1;
        (c.1, c.2, self.last_total) = (self.revision, false, None);
        true
    }

    pub fn append(&mut self, index: usize, text: &str) -> bool {
        let Some(c) = self.cells.get_mut(index) else {
            return false;
        };
        let (CellKind::Assistant(s) | CellKind::Reasoning(s) | CellKind::Btw { answer: s, .. }) =
            &mut c.0
        else {
            return false;
        };
        s.push_str(text);
        self.revision += 1;
        (c.1, self.last_total) = (self.revision, None);
        true
    }

    pub fn has_notice_since(&self, index: usize, level: NoticeLevel, text: &str) -> bool {
        self.cells
            .iter()
            .skip(index)
            .any(|c| matches!(&c.0, CellKind::Notice(l, m) if *l == level && m == text))
    }

    pub fn find_tool(&self, call_id: &str) -> Option<usize> {
        self.cells
            .iter()
            .rposition(|c| matches!(&c.0, CellKind::Tool(t) if t.contains(call_id)))
    }

    pub fn finish_running_tools(&mut self, status: ToolStatus) {
        for i in 0..self.cells.len() {
            if matches!(&self.cells[i].0, CellKind::Tool(t) if t.running()) {
                self.update(i, |k| {
                    if let CellKind::Tool(t) = k {
                        t.finish_running(status);
                    }
                });
            }
        }
    }

    fn measure(
        &mut self,
        mut out: Option<&mut Vec<usize>>,
        total: &mut usize,
        needed: usize,
        floor: usize,
        evict: usize,
        th: &Theme,
    ) -> usize {
        let w = self.last_width;
        let mut i = self.cells.len() - out.as_ref().map_or(0, |v| v.len());
        while i > 0 && (*total < needed || i > floor) {
            i -= 1;
            let r = self.rows(i, w, th);
            *total += r;
            if let Some(v) = &mut out {
                v.push(r);
            }
            if *total <= evict
                && let Some(Some(l)) = self.cache.get_mut(i)
            {
                l.release(self.cells[i].1 == self.revision);
            }
        }
        i
    }

    fn limit(&mut self, needed: usize) -> Option<usize> {
        if self.last_total.is_none() {
            let Some(found) = self.with_theme(|t, th| {
                let mut total = 0;
                (t.measure(
                    None,
                    &mut total,
                    needed,
                    0,
                    needed.saturating_sub(t.last_height),
                    th,
                ) == 0)
                    .then_some(total)
            }) else {
                return Some(0);
            };
            self.last_total = found;
        }
        self.last_total.map(|t| t.saturating_sub(self.last_height))
    }

    fn clamp(&mut self, s: usize) -> usize {
        self.limit(s.saturating_add(self.last_height))
            .map_or(s, |l| s.min(l))
    }
    pub fn scroll_up(&mut self, lines: usize) {
        self.scroll = self.clamp(self.scroll.saturating_add(lines));
    }
    pub fn scroll_down(&mut self, lines: usize) {
        if self.scroll > 0 {
            self.scroll = self.clamp(self.scroll).saturating_sub(lines);
        }
    }

    pub fn scroll_to(&mut self, index: usize) {
        if index >= self.cells.len() {
            return;
        }
        let Some(total) = self.with_theme(|t, th| {
            (index..t.cells.len())
                .map(|c| t.rows(c, t.last_width, th))
                .sum::<usize>()
        }) else {
            return;
        };
        (self.scroll, self.anchor) = (
            total.saturating_sub(usize::from(index > 0) + self.last_height),
            Some((index, total)),
        );
    }

    pub fn scroll_to_top(&mut self) {
        if let (Some(lim), Some(total)) = (self.limit(usize::MAX), self.last_total) {
            (self.scroll, self.anchor) = (lim, Some((0, total)));
        }
    }

    pub fn select_start(&mut self, column: u16, row: u16) -> bool {
        let Some(anchor) = self
            .area
            .contains(Position::new(column, row))
            .then(|| self.point_at(row))
            .flatten()
        else {
            return false;
        };
        self.selection = Some((anchor, None, None));
        true
    }

    pub fn select_to(&mut self, row: u16) -> bool {
        let Some(prev) = self.selection.map(sel_bounds) else {
            return false;
        };
        let head = self.point_at(row);
        if let Some(sel) = &mut self.selection {
            (sel.1, sel.2) = (head, Some(row));
        }
        self.selection.and_then(sel_bounds) != prev
    }

    pub fn autoscroll(&mut self) -> bool {
        let Some(row) = self.selection.and_then(|s| s.2) else {
            return false;
        };
        let (prev, top, bot) = (
            self.scroll,
            self.area.top(),
            self.area.bottom().saturating_sub(1),
        );
        if row <= top {
            self.scroll_up(usize::from(top - row) + 1);
        } else if row >= bot {
            self.scroll_down(usize::from(row - bot) + 1);
        }
        self.scroll != prev
    }

    pub fn autoscrolling(&self) -> bool {
        self.selection
            .and_then(|s| s.2)
            .is_some_and(|r| r <= self.area.top() || r + 1 >= self.area.bottom())
    }

    pub fn select_end(&mut self) -> Option<String> {
        let (start, end) = sel_bounds(self.selection.take()?)?;
        let mut cells = Vec::new();
        for i in start.0..=end.0 {
            let Some(rows) = self.cell_rows(i) else {
                continue;
            };
            let (first, last) = (
                if i == start.0 { start.1 } else { 0 },
                if i == end.0 {
                    end.1
                } else {
                    rows.len().saturating_sub(1)
                },
            );
            if last < rows.len() {
                let text = selected_text(&rows, first, last, &self.cells[i].0, self.mode);
                if !text.is_empty() {
                    cells.push(text);
                }
            }
        }
        let text = cells.join("\n\n");
        (!text.is_empty()).then_some(text)
    }

    pub fn link_at(&mut self, column: u16, row: u16) -> Option<String> {
        if !self.area.contains(Position::new(column, row)) {
            return None;
        }
        let pt = *self.screen.get(usize::from(row - self.area.top()))?;
        let rows = self.cell_rows(pt.0)?;
        let col = column - self.area.left();
        let (p, r) = rows.part(pt.1);
        p.links
            .iter()
            .find(|(s, l)| *s == r && (l.start..l.end).contains(&col))
            .map(|(_, l)| l.destination.to_string())
            .or_else(|| url_at(&rows, pt.1, col, self.last_width))
            .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
    }

    fn point_at(&self, row: u16) -> Option<Point> {
        self.screen
            .get(usize::from(row.saturating_sub(self.area.top())))
            .or(self.screen.last())
            .copied()
    }
    fn cell_rows(&mut self, i: usize) -> Option<Rows> {
        (i < self.cells.len())
            .then(|| self.with_theme(|t, th| t.layout(i, t.last_width, th)))
            .flatten()
    }
    fn hidden(&self, i: usize) -> bool {
        self.mode == DisplayMode::Collapsed && self.cells[i].3
    }
    fn shown_before(&self, i: usize) -> Option<usize> {
        (0..i).rev().find(|&p| !self.hidden(p))
    }

    fn joined(&self, i: usize) -> bool {
        self.mode == DisplayMode::Collapsed
            && !self.hidden(i)
            && (i + 1..self.cells.len())
                .find(|&n| !self.hidden(n))
                .is_some_and(|n| joins(&self.cells[i].0, &self.cells[n].0))
    }

    fn run_start(&self, i: usize) -> usize {
        if self.mode != DisplayMode::Collapsed || self.hidden(i) {
            return i;
        }
        let mut s = i;
        while let Some(p) = self.shown_before(s)
            && joins(&self.cells[p].0, &self.cells[s].0)
        {
            s = p;
        }
        s
    }

    fn key(&self, i: usize, w: u16) -> CacheKey {
        let joined = self.joined(i);
        let run = if joined {
            0
        } else {
            (self.run_start(i)..i)
                .map(|m| self.cells[m].1)
                .max()
                .unwrap_or(0)
        };
        (
            w,
            self.cells[i].1,
            self.mode,
            self.reasoning,
            self.quiet,
            joined,
            run,
        )
    }

    fn rows(&mut self, i: usize, w: u16, th: &Theme) -> usize {
        if self.joined(i) || self.hidden(i) {
            return 0;
        }
        match &self.cache[i] {
            Some(l) if l.0 == self.key(i, w) => l.1,
            _ => self.layout(i, w, th).len(),
        }
    }

    fn layout(&mut self, index: usize, width: u16, theme: &Theme) -> Rows {
        let key = self.key(index, width);
        if let Some(l) = &self.cache[index]
            && l.0 == key
            && let Some(rows) = &l.2
        {
            return rows.clone();
        }
        let _span = nanocode_trace::info_span!("tui.transcript.layout", cell.index = index, width)
            .entered();
        let prev = self.cache[index].take();
        let cell = &self.cells[index];
        let (mut hl, stable) = prev.map_or_else(Default::default, |l| {
            let ok = cell.2 && l.0.0 == width && l.0.2 == key.2 && l.0.3 == key.3 && l.0.4 == key.4;
            (l.3, l.4.filter(|_| ok))
        });
        if key.5
            || self.hidden(index)
            || (!theme.turn_stats() && matches!(cell.0, CellKind::Summary(_)))
        {
            let rows = Rows(Rc::default(), Rc::default());
            self.cells[index].2 = true;
            self.cache[index] = Some(Layout(key, 0, Some(rows.clone()), hl, None));
            return rows;
        }
        let start = self.run_start(index);
        let run: Vec<_> = self.cells[start..=index]
            .iter()
            .filter_map(|m| match &m.0 {
                CellKind::Tool(t) if start < index => Some(t),
                _ => None,
            })
            .collect();
        let cx = Cx {
            tr: self,
            theme,
            width,
            run,
        };
        let before = self.shown_before(start);
        let is_step = |k: &CellKind| matches!(k, CellKind::Reasoning(_) | CellKind::Tool(_));
        let tight =
            cx.quiet() && is_step(&cell.0) && before.is_some_and(|p| is_step(&self.cells[p].0));
        let (rows, stable) = cx
            .stream(&cell.0, index, stable, &mut hl)
            .unwrap_or_else(|| {
                let mut out = Output::default();
                if let (CellKind::Notice(_, text), true) = (&cell.0, cell.3) {
                    out.prefixed(
                        wrap_plain(
                            &esc(text),
                            width.saturating_sub(2),
                            theme.border().into(),
                            false,
                            &Part::Text,
                            0,
                        ),
                        Span::raw("  "),
                        Span::raw("  "),
                    );
                } else {
                    if before.is_some() && !tight {
                        out.push(Line::default(), None);
                    }
                    let from = cell_bg(&cell.0, &cx.run, theme).map(|c| {
                        out.push(Line::default(), None);
                        (out.lines.len() - 1, c)
                    });
                    cx.render(&cell.0, &mut out);
                    if let Some((from, c)) = from {
                        out.push(Line::default(), None);
                        for l in &mut out.lines[from..] {
                            paint_bg(l, width, c);
                        }
                    }
                }
                (Rows(Rc::default(), Rc::new(out)), None)
            });
        self.cells[index].2 = true;
        self.cache[index] = Some(Layout(key, rows.len(), Some(rows.clone()), hl, stable));
        rows
    }

    pub fn render(&mut self, area: Rect, buffer: &mut Buffer, theme: &Theme, spinner: &str) {
        let _span = nanocode_trace::info_span!(
            "tui.transcript.render",
            width = area.width,
            height = area.height
        )
        .entered();
        self.spinner_cells.clear();
        self.clock_deadline = None;
        if area.width == 0 || area.height == 0 {
            return;
        }
        let (width, height) = (area.width, usize::from(area.height));
        if width != self.last_width {
            self.selection = None;
        }
        self.last_width = width;
        if self.theme.as_ref() != Some(theme) {
            self.invalidate();
            self.theme = Some(theme.clone());
        }
        let count = self.cells.len();
        let pinned = self.scroll > 0 || self.selection.is_some();
        let floor = self
            .anchor
            .filter(|_| pinned)
            .map_or(count, |(f, _)| f.min(count));
        let (mut layouts, mut total) = (Vec::new(), 0);
        self.measure(
            Some(&mut layouts),
            &mut total,
            self.scroll.saturating_add(height),
            floor,
            self.scroll,
            theme,
        );
        if pinned
            && let Some((first, lines)) = self.anchor
            && first <= count
            && count - first <= layouts.len()
        {
            self.scroll += layouts[..count - first]
                .iter()
                .sum::<usize>()
                .saturating_sub(lines);
        }
        self.measure(
            Some(&mut layouts),
            &mut total,
            self.scroll.saturating_add(height),
            count,
            self.scroll,
            theme,
        );
        let first = count - layouts.len();
        (self.anchor, self.last_total, self.last_height) =
            (Some((first, total)), (first == 0).then_some(total), height);
        self.scroll = self.scroll.min(total.saturating_sub(height));
        let end = total - self.scroll;
        let start = end.saturating_sub(height);
        let (mut offset, mut visible) = (0, Vec::new());
        for (i, &lines) in (first..count).zip(layouts.iter().rev()) {
            if lines > 0 && offset + lines > start && offset < end {
                visible.push((i, offset));
            }
            offset += lines;
            if offset >= end {
                break;
            }
        }
        let shown = match (visible.first(), visible.last()) {
            (Some(&(t, _)), Some(&(b, _))) => t..b + 1,
            _ => 0..0,
        };
        for (i, slot) in self.cache.iter_mut().enumerate() {
            if !shown.contains(&i)
                && let Some(l) = slot
            {
                l.release(self.cells[i].1 == self.revision);
            }
        }
        self.area = area.intersection(buffer.area);
        self.screen.clear();
        let mut rows_iter = self.area.rows().filter(|r| !r.is_empty());
        'layouts: for (i, off) in visible {
            let layout = self.layout(i, width, theme);
            for row in start.saturating_sub(off)..(end - off).min(layout.len()) {
                let Some(ra) = rows_iter.next() else {
                    break 'layouts;
                };
                let (part, local) = layout.part(row);
                if part.spinners.iter().any(|(s, _)| *s == local) {
                    let now = Instant::now();
                    for &(_, _, st) in part.clocks.iter().filter(|(s, ..)| *s == local) {
                        let d = elapsed_label_deadline(st, now);
                        self.clock_deadline = Some(self.clock_deadline.map_or(d, |c| c.min(d)));
                    }
                    let sc = &mut self.spinner_cells;
                    render_line(&layout.animated(row, spinner), ra, buffer, |span, x| {
                        if x < ra.right() && part.spinners.contains(&(local, span)) {
                            sc.push(Position::new(x, ra.y));
                        }
                    });
                } else {
                    render_line(&part.lines[local], ra, buffer, |_, _| {});
                }
                self.screen.push((i, row));
            }
        }
        if self.scroll == 0
            && self.selection.is_none()
            && let Some(&top) = self.screen.first()
        {
            self.scroll_off(top, spinner);
        }
        if let Some(p) = self.selection.and_then(|s| s.2) {
            let head = self.point_at(p);
            if let Some(sel) = &mut self.selection {
                sel.1 = head;
            }
        }
        if let Some((a, b)) = self.selection.and_then(sel_bounds) {
            let rev = Style::new().add_modifier(Modifier::REVERSED);
            for (y, pt) in (self.area.y..).zip(&self.screen) {
                if (a..=b).contains(pt) {
                    buffer.set_style(Rect::new(self.area.x, y, self.area.width, 1), rev);
                }
            }
        }
        if self.scroll > 0 {
            let label = format!(" ↓ {} more lines · end to follow ", self.scroll);
            let w = u16::try_from(label.chars().count())
                .unwrap_or(u16::MAX)
                .min(area.width);
            let x = area.x + area.width - w;
            let vis = Rect::new(x, area.y + area.height - 1, w, 1).intersection(buffer.area);
            if !vis.is_empty() {
                let text: String = label.chars().skip(usize::from(vis.x - x)).collect();
                buffer.set_stringn(
                    vis.x,
                    vis.y,
                    text,
                    usize::from(vis.width),
                    Style::from(theme.code_background()).bg(theme.accent()),
                );
            }
        }
    }
}

fn cell_bg(kind: &CellKind, run: &[&ToolCell], t: &Theme) -> Option<Color> {
    match kind {
        CellKind::User(_) => Some(t.user_background()),
        CellKind::Tool(tool) => {
            let r = if run.is_empty() {
                std::slice::from_ref(&tool)
            } else {
                run
            };
            Some(if r.iter().any(|x| x.running()) {
                t.tool_background()
            } else if r.iter().any(|x| x.unsuccessful()) {
                t.tool_failure_background()
            } else if r.iter().all(|x| x.status == ToolStatus::Completed) {
                t.tool_success_background()
            } else {
                t.tool_background()
            })
        }
        _ => None,
    }
    .filter(|&c| c != Color::Reset)
}

fn paint_bg(line: &mut Line<'static>, width: u16, color: Color) {
    line.spans.push(Span::raw(
        " ".repeat(usize::from(width).saturating_sub(line.width())),
    ));
    line.style = line.style.patch(Style::new().bg(color));
}

fn prefixed(line: Line<'static>, prefix: Span<'static>) -> Line<'static> {
    let mut spans = Vec::with_capacity(line.spans.len() + 1);
    spans.push(prefix);
    spans.extend(line.spans);
    Line::from(spans).style(line.style)
}

fn wrap_plain(text: &str, w: u16, style: Style, ws: bool, part: &Part, first: usize) -> Vec<Row> {
    markdown::wrap_plain_rows(text, w, style, ws, |l, i| {
        (l, Some((part.clone(), Extent::Line(first + i))))
    })
}

fn rendered(layout: markdown::Layout) -> Vec<Row> {
    layout
        .lines
        .into_iter()
        .zip(layout.sources)
        .map(|(l, r)| (l, r.map(|r| (Part::Text, Extent::Bytes(r)))))
        .collect()
}

struct Cx<'a> {
    tr: &'a Transcript,
    theme: &'a Theme,
    width: u16,
    run: Vec<&'a ToolCell>,
}

impl Cx<'_> {
    const fn quiet(&self) -> bool {
        self.tr.quiet && matches!(self.tr.mode, DisplayMode::Collapsed)
    }
    const fn reasoning(&self) -> bool {
        (self.tr.reasoning && !self.tr.quiet) || !matches!(self.tr.mode, DisplayMode::Collapsed)
    }

    fn stream(
        &self,
        kind: &CellKind,
        index: usize,
        stable: Option<Stable>,
        hl: &mut markdown::Highlights,
    ) -> Option<(Rows, Option<Stable>)> {
        let t = self.theme;
        let thinking = sty(t.muted(), Modifier::ITALIC);
        let bar = Style::from(t.thinking_medium());
        let (text, plain_style, first, rest) = match kind {
            CellKind::Assistant(s) => {
                let (f, r) = marker(t, Span::styled("● ", t.text()));
                (s, None, f, r)
            }
            CellKind::Reasoning(s) if self.reasoning() => {
                let (f, r) = marker(t, Span::styled("∴ ", thinking));
                (s, Some(thinking), f, r)
            }
            CellKind::Btw { answer, .. } => (
                answer,
                None,
                Span::styled("┃ ", bar),
                Span::styled("┃ ", bar),
            ),
            _ => return None,
        };
        let width = self.width.saturating_sub(2);
        let ok = |s: &Stable| plain_style.is_some() || markdown::self_contained(&text[s.2..]);
        let mut st = stable.filter(ok).unwrap_or_else(|| {
            let mut rows = Output::default();
            if index > 0 {
                rows.push(Line::default(), None);
            }
            if let CellKind::Btw { question, done, .. } = kind {
                let bb = bar.add_modifier(Modifier::BOLD);
                let mut h = vec![Span::styled("┃ ", bar), Span::styled("btw", bb)];
                if !done {
                    h.extend([Span::raw(" "), Span::styled(SPINNER_SLOT, bb)]);
                }
                h.push(Span::styled(
                    format!("  {}", esc_inline(question)),
                    t.muted(),
                ));
                rows.push(Line::from(h), whole(Part::Question));
            }
            let bytes = if matches!(kind, CellKind::Reasoning(_)) {
                text.len() - text.trim_start().len()
            } else {
                0
            };
            Stable(Rc::new(rows), 0, bytes, 0)
        });
        let commit = width > 0 && ok(&st);
        let mut links = Vec::new();
        let (body, cp) = match plain_style {
            None => {
                let (mut layout, cp) = markdown::render_from(text, st.2, st.3, width, t, hl);
                links = std::mem::take(&mut layout.links);
                (rendered(layout), cp.filter(|_| commit))
            }
            Some(style) => {
                let tail = text[st.2..].trim_end();
                let wrap =
                    |s: &str, l: usize| wrap_plain(&esc(s), width, style, false, &Part::Text, l);
                if let Some(end) = memchr::memrchr(b'\n', tail.as_bytes()).filter(|&e| {
                    commit && memchr::memchr2(0x1b, b'\r', &tail.as_bytes()[..e]).is_none()
                }) {
                    let n = memchr::memchr_iter(b'\n', &tail.as_bytes()[..end]).count() + 1;
                    let mut rows = wrap(&tail[..end], st.3);
                    let cp = markdown::Checkpoint {
                        bytes: st.2 + end + 1,
                        lines: rows.len(),
                        blocks: st.3 + n,
                    };
                    rows.extend(wrap(&tail[end + 1..], cp.blocks));
                    (rows, Some(cp))
                } else {
                    (wrap(tail, st.3), None)
                }
            }
        };
        let head = Rc::make_mut(&mut st.0);
        let mut tail = Output::default();
        let mut links = links.into_iter();
        let cut = cp.map_or(0, |c| c.lines);
        for (r, (line, src)) in body.into_iter().enumerate() {
            let p = if st.1 == 0 && r == 0 {
                first.clone()
            } else {
                rest.clone()
            };
            let dst = if r < cut { &mut *head } else { &mut tail };
            dst.push_linked(line, p, src, links.next().unwrap_or_default(), |x| x);
        }
        if let Some(cp) = cp {
            (st.1, st.2, st.3) = (st.1 + cp.lines, cp.bytes, cp.blocks);
        }
        Some((
            Rows(Rc::clone(&st.0), Rc::new(tail)),
            (st.1 > 0).then_some(st),
        ))
    }

    fn render(&self, kind: &CellKind, out: &mut Output) {
        let t = self.theme;
        match kind {
            CellKind::User(text) => {
                let (f, r) = marker(t, Span::styled("› ", sty(t.accent(), Modifier::BOLD)));
                if t.user_markdown() {
                    self.chat(text, out, &f, &r, |mut l| {
                        l.style = l.style.add_modifier(Modifier::BOLD);
                        l
                    });
                } else {
                    out.prefixed(
                        wrap_plain(
                            &esc(text),
                            self.width.saturating_sub(2),
                            sty(t.text(), Modifier::BOLD),
                            true,
                            &Part::Text,
                            0,
                        ),
                        f,
                        r,
                    );
                }
            }
            CellKind::Said(said) => {
                let bar = said
                    .bar
                    .map_or_else(|| Span::raw("  "), |c| Span::styled("▎ ", c));
                let bg = said.band.then(|| t.code_background());
                let finish = |mut l: Line<'static>| {
                    if let Some(c) = bg {
                        paint_bg(&mut l, self.width, c);
                    }
                    l
                };
                if said.header.is_none()
                    && let Some(gap) = out.lines.last_mut()
                {
                    *gap = finish(prefixed(Line::default(), bar.clone()));
                }
                if let Some(h) = &said.header
                    && let Some(l) =
                        markdown::wrap_spans(&h.spans, self.width.saturating_sub(2), true)
                            .into_iter()
                            .next()
                {
                    out.push(finish(prefixed(l, bar.clone())), whole(Part::Question));
                }
                self.chat(&said.text, out, &bar, &bar, finish);
            }
            CellKind::Assistant(_) | CellKind::Btw { .. } => {}
            CellKind::Reasoning(text) => {
                let style = sty(t.muted(), Modifier::ITALIC);
                let s = unicode::ellipsize(
                    esc_inline(text.trim().lines().next().unwrap_or_default())
                        .trim_matches('*')
                        .trim(),
                    usize::from(self.width).saturating_sub(23),
                );
                let mut spans = vec![Span::styled("∴ thinking", style)];
                if !s.is_empty() {
                    spans.push(Span::styled(format!(" · {s}"), style));
                }
                spans.push(Span::styled("  (ctrl+o)", t.border()));
                if let Some(l) = markdown::wrap_spans(&spans, self.width, true)
                    .into_iter()
                    .next()
                {
                    out.push(l, whole(Part::Text));
                }
            }
            CellKind::Tool(tool) => self.tool(tool, &self.run, tool.depth, out, &mut 0),
            CellKind::Notice(level, text) => {
                let (icon, color) = match level {
                    NoticeLevel::Info => ("ℹ ", t.muted()),
                    NoticeLevel::Warning => ("⚠ ", t.thinking_high()),
                    NoticeLevel::Error => ("✗ ", t.thinking_max()),
                };
                let (style, ind) = (Style::from(color), self.width.saturating_sub(2));
                for (i, line) in esc(text).split('\n').enumerate() {
                    let url = i > 0
                        && line.len() > usize::from(ind)
                        && (line.starts_with("https://") || line.starts_with("http://"))
                        && line.bytes().all(url_byte);
                    let (w, f, r) = if url {
                        (self.width, Span::raw(""), Span::raw(""))
                    } else if i == 0 {
                        (ind, Span::styled(icon, style), Span::raw("  "))
                    } else {
                        (ind, Span::raw("  "), Span::raw("  "))
                    };
                    out.prefixed(wrap_plain(line, w, style, false, &Part::Text, i), f, r);
                }
            }
            CellKind::Summary(text) => {
                let label = format!(" {} ", esc_inline(text));
                let fill = usize::from(self.width).saturating_sub(label.chars().count() + 2);
                out.push(
                    Line::from(vec![
                        Span::styled("──", t.border()),
                        Span::styled(label, t.muted()),
                        Span::styled("─".repeat(fill), t.border()),
                    ]),
                    whole(Part::Text),
                );
            }
        }
    }

    fn chat(
        &self,
        text: &str,
        out: &mut Output,
        first: &Span<'static>,
        rest: &Span<'static>,
        finish: impl Fn(Line<'static>) -> Line<'static>,
    ) {
        let mut layout = markdown::render_chat(text, self.width.saturating_sub(2), self.theme);
        let mut links = std::mem::take(&mut layout.links).into_iter();
        for (i, (l, src)) in rendered(layout).into_iter().enumerate() {
            out.push_linked(
                l,
                if i == 0 { first.clone() } else { rest.clone() },
                src,
                links.next().unwrap_or_default(),
                &finish,
            );
        }
    }

    fn tool(
        &self,
        tool: &ToolCell,
        run: &[&ToolCell],
        depth: usize,
        out: &mut Output,
        ordinal: &mut usize,
    ) {
        let (id, nested) = (*ordinal, *ordinal > 0);
        *ordinal += 1;
        let indent = "  ".repeat(depth);
        self.header(tool, run, &indent, id, out);
        let collapsed = self.tr.mode == DisplayMode::Collapsed;
        let inner = self
            .width
            .saturating_sub(u16::try_from(indent.len() + 4).unwrap_or(u16::MAX));
        let gutter = Style::from(self.theme.border());
        if !self.quiet()
            && (!nested || !collapsed || tool.input_body == ToolBody::Diff)
            && !tool.input.trim().is_empty()
        {
            let is_js = tool.input_body == ToolBody::Code
                && self.tr.mode != DisplayMode::Raw
                && matches!(tool.language.as_str(), "js" | "javascript");
            let input = if is_js {
                Cow::Owned(beautify(&tool.input, "  "))
            } else {
                Cow::Borrowed(tool.input.as_str())
            };
            let bar = Span::styled(format!("{indent}  │ "), gutter);
            out.prefixed(
                self.format_body(
                    &input,
                    tool.input_body,
                    &tool.language,
                    inner,
                    &Part::Input(id),
                    false,
                    is_js,
                ),
                bar.clone(),
                bar,
            );
        }
        let mut start = 0;
        for (pos, child) in tool.children.iter().enumerate() {
            if collapsed
                && tool
                    .children
                    .get(pos + 1)
                    .is_some_and(|n| related(child, n))
            {
                *ordinal += 1;
                continue;
            }
            let cr: Vec<_> = tool.children[start..=pos]
                .iter()
                .filter(|_| start < pos)
                .collect();
            self.tool(child, &cr, depth + 1, out, ordinal);
            start = pos + 1;
        }
        let raw = if self.tr.mode == DisplayMode::Raw && !tool.raw_output.is_empty() {
            &tool.raw_output
        } else {
            &tool.output
        };
        let output = if tool.status == ToolStatus::Failed {
            esc(raw)
        } else {
            Cow::Borrowed(raw.as_str())
        };
        let failed_inline = tool.status == ToolStatus::Failed && tool.exit_code.is_none();
        if !(collapsed && failed_inline)
            && ((!nested && !self.quiet() && tool.output_preview)
                || !collapsed
                || tool.unsuccessful())
            && !output.trim().is_empty()
        {
            let (kind, lang) = if self.tr.mode == DisplayMode::Raw {
                (ToolBody::Text, "")
            } else {
                (tool.output_body, tool.language.as_str())
            };
            let rows = self.format_body(&output, kind, lang, inner, &Part::Output(id), true, false);
            out.prefixed(
                rows,
                Span::styled(format!("{indent}  └ "), gutter),
                Span::styled(format!("{indent}    "), gutter),
            );
        }
    }

    fn header(
        &self,
        tool: &ToolCell,
        run: &[&ToolCell],
        indent: &str,
        id: usize,
        out: &mut Output,
    ) {
        let t = self.theme;
        let collapsed = self.tr.mode == DisplayMode::Collapsed;
        let running = run
            .iter()
            .chain([&tool])
            .any(|m| m.status == ToolStatus::Running);
        let (icon, color) = match tool.status {
            _ if running => (SPINNER_SLOT, t.accent()),
            ToolStatus::Running => (SPINNER_SLOT, t.accent()),
            ToolStatus::Completed if !tool.unsuccessful() => ("✓", t.thinking_low()),
            ToolStatus::Completed | ToolStatus::Failed => ("✗", t.thinking_max()),
            ToolStatus::Cancelled => ("⊘", t.muted()),
            ToolStatus::Yielded => ("↻", t.accent()),
        };
        let (muted, fail) = (Style::from(t.muted()), Style::from(t.thinking_max()));
        let lead = [
            Span::raw(indent.to_owned()),
            Span::styled(icon, color),
            Span::raw(" "),
            Span::styled(
                esc_inline(&tool.name).into_owned(),
                sty(t.text(), Modifier::BOLD),
            ),
        ];
        let (mut tail, mut clock) = (Vec::new(), None);
        if !run.is_empty() {
            tail.push(meta(format!("{} calls", run.len()), muted));
        } else if let Some(d) = tool.duration {
            tail.push(meta(
                format_duration(u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)),
                muted,
            ));
        }
        if tool.duration.is_none() && tool.status == ToolStatus::Running {
            clock = Some((tail.len(), tool.started_at));
            tail.push(Span::styled("", muted));
        }
        if let Some(code) = tool.exit_code.filter(|&c| c != 0) {
            tail.push(meta(format!("exit {code}"), fail));
        }
        if run.is_empty() {
            for d in &tool.details {
                tail.push(meta(esc_inline(d), muted));
            }
        }
        let reason = (collapsed && tool.status == ToolStatus::Failed && tool.exit_code.is_none())
            .then(|| tool.output.lines().map(str::trim).find(|l| !l.is_empty()))
            .flatten()
            .map(|l| format!(" · {}", esc_inline(l)));
        let res = clock.map_or(0, |(_, s)| {
            unicode::width(&format!(
                " · {}",
                elapsed_label(Instant::now().saturating_duration_since(s))
            ))
        });
        let avail = usize::from(self.width)
            .saturating_sub(lead.iter().chain(&tail).map(Span::width).sum::<usize>() + res);
        let title = if run.is_empty() {
            esc_inline(&shown_title(tool, collapsed)).into_owned()
        } else {
            String::new()
        };
        let tw = if !run.is_empty() {
            avail
        } else if title.is_empty() {
            0
        } else {
            unicode::width(&title) + 1
        };
        let r_room = reason
            .as_deref()
            .map_or(0, unicode::width)
            .min(avail - tw.min(avail / 2));
        let t_room = (avail - r_room).saturating_sub(1);
        let mut header = Vec::from(lead);
        let text = if t_room == 0 || tw == 0 {
            String::new()
        } else if run.is_empty() {
            unicode::ellipsize(&title, t_room)
        } else {
            listed(run, collapsed, t_room)
        };
        if !text.is_empty() {
            header.push(Span::styled(format!(" {text}"), muted));
        }
        if let Some((slot, started)) = clock {
            out.clocks
                .push((out.lines.len(), header.len() + slot, started));
        }
        header.extend(tail);
        if let Some(r) = reason.filter(|_| r_room > 0) {
            header.push(Span::styled(unicode::ellipsize(&r, r_room), fail));
        }
        out.push(Line::from(header), whole(Part::Header(id)));
    }

    fn format_body(
        &self,
        text: &str,
        body: ToolBody,
        lang: &str,
        width: u16,
        part: &Part,
        tail: bool,
        whole_src: bool,
    ) -> Vec<Row> {
        let _span =
            nanocode_trace::info_span!("tui.tool.format", text.bytes = text.len(), width).entered();
        let preview = match body {
            ToolBody::Diff => self.tr.policy.collapsed_diff_lines,
            _ => self.tr.policy.collapsed_preview_lines,
        };
        let max_rows = if !tail && self.tr.mode == DisplayMode::Collapsed {
            preview
        } else {
            usize::MAX
        };
        let text = sanitize_terminal_text(text.trim_end());
        let (mut rows, total) = match body {
            ToolBody::Diff => {
                let (lines, total) = diff::render_rows(&text, width, self.theme, max_rows);
                (
                    lines
                        .into_iter()
                        .map(|l| (l, whole(part.clone())))
                        .collect(),
                    total,
                )
            }
            ToolBody::Code => {
                let assets = highlight::assets();
                let mut hl = HighlightLines::new(
                    highlight::syntax_for_token(&assets.syntaxes, lang),
                    highlight::theme(),
                );
                let (mut lines, mut total) = (Vec::new(), 0);
                for (i, line) in text.lines().enumerate() {
                    if lines.len() >= max_rows {
                        total += highlight::wrap_spans(&[Span::raw(line)], width).len();
                        continue;
                    }
                    for spans in
                        highlight::wrap(highlight::line(&mut hl, line, &assets.syntaxes), width)
                    {
                        total += 1;
                        if lines.len() < max_rows {
                            lines.push((Line::from(spans), Some((part.clone(), Extent::Line(i)))));
                        }
                    }
                }
                (lines, total)
            }
            ToolBody::Text => {
                let lines = wrap_plain(&text, width, self.theme.muted().into(), true, part, 0);
                let total = lines.len();
                (lines, total)
            }
        };
        if whole_src {
            rows.iter_mut()
                .for_each(|(_, src)| *src = whole(part.clone()));
        }
        let lim = if self.tr.mode == DisplayMode::Collapsed {
            preview.min(total)
        } else {
            total
        };
        let (hidden, skip) = (total - lim, rows.len() - lim);
        let mut shown: Vec<Row> = if tail {
            rows.into_iter().skip(skip).collect()
        } else {
            rows.into_iter().take(lim).collect()
        };
        if hidden > 0 {
            let hint = (
                Line::styled(
                    format!("… {hidden} more lines (ctrl+o to expand)"),
                    sty(self.theme.muted(), Modifier::ITALIC),
                ),
                whole(part.clone()),
            );
            if tail {
                shown.insert(0, hint);
            } else {
                shown.push(hint);
            }
        }
        shown
    }
}

fn render_line(line: &Line<'_>, area: Rect, buffer: &mut Buffer, mut at: impl FnMut(usize, u16)) {
    if line.alignment.is_some_and(|a| a != Alignment::Left) {
        Paragraph::new(line.clone()).render(area, buffer);
        return;
    }
    let start = buffer.index_of(area.x, area.y);
    let cells = &mut buffer.content[start..start + usize::from(area.width)];
    let mut used = 0;
    for (i, span) in line.spans.iter().enumerate() {
        if let Ok(col) = u16::try_from(used) {
            at(i, area.x.saturating_add(col));
        }
        let (style, content) = (line.style.patch(span.style), span.content.as_ref());
        if content.bytes().all(|b| matches!(b, b' '..=b'~')) {
            for j in 0..content.len() {
                let Some(c) = cells.get_mut(used) else { return };
                c.set_symbol(&content[j..=j]).set_style(style);
                used += 1;
            }
            continue;
        }
        for g in unicode::graphemes(content).filter(|g| !g.contains(char::is_control)) {
            let w = usize::from(symbol_width(g));
            if w > cells.len() {
                continue;
            }
            if used + w > cells.len() {
                return;
            }
            if w > 0 {
                cells[used].set_symbol(g).set_style(style);
            }
            used += w;
        }
    }
}

fn selected_text(
    rows: &Rows,
    first: usize,
    last: usize,
    kind: &CellKind,
    mode: DisplayMode,
) -> String {
    let head = rows
        .src(first)
        .filter(|&t| first.checked_sub(1).and_then(|r| rows.src(r)) == Some(t))
        .map_or(0, |t| {
            (first..=last)
                .take_while(|&r| rows.src(r) == Some(t))
                .count()
        });
    let tail = rows
        .src(last)
        .filter(|&b| rows.src(last + 1) == Some(b))
        .map_or(0, |b| {
            (first + head..=last)
                .rev()
                .take_while(|&r| rows.src(r) == Some(b))
                .count()
        });
    let mid = first + head..last + 1 - tail;
    let leading = mid.clone().take_while(|&r| rows.src(r).is_none()).count();
    let trailing = mid
        .clone()
        .skip(leading)
        .rev()
        .take_while(|&r| rows.src(r).is_none())
        .count();
    let mut parts: Vec<(&Part, Cow<'_, str>, bool, Option<Range<usize>>)> = Vec::new();
    for (part, extent) in mid.filter_map(|r| rows.src(r)) {
        if parts.last().is_none_or(|g| g.0 != part) {
            let Some(text) = part_text(kind, part, mode) else {
                continue;
            };
            parts.push((part, text, false, None));
        }
        let (_, text, whole, range) = parts.last_mut().unwrap();
        let r = match extent {
            Extent::Whole => {
                *whole = true;
                None
            }
            Extent::Bytes(r) => Some(lines_around(text, r.clone())),
            Extent::Line(l) => line_range(text, *l),
        };
        if let Some(r) = r {
            *range = Some(
                range
                    .as_ref()
                    .map_or(r.clone(), |a| a.start.min(r.start)..a.end.max(r.end)),
            );
        }
    }
    let raw = parts
        .into_iter()
        .filter_map(|(_, text, whole, range)| {
            Some(
                strip_terminal_controls(if whole {
                    text.trim_end()
                } else {
                    &text[range?]
                })
                .into_owned(),
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let shown = |r: Range<usize>| {
        r.map(|i| content(rows.line(i)).trim_end().to_owned())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let mut out = Vec::new();
    if head > 0 {
        out.push(shown(first..first + head));
    }
    out.extend(std::iter::repeat_n(String::new(), leading));
    if !raw.is_empty() {
        out.push(raw);
    }
    out.extend(std::iter::repeat_n(String::new(), trailing));
    if tail > 0 {
        out.push(shown(last + 1 - tail..last + 1));
    }
    out.join("\n").trim_matches('\n').to_owned()
}

fn content(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .skip(1)
        .map(|s| s.content.as_ref())
        .collect()
}

fn url_at(rows: &Rows, row: usize, column: u16, width: u16) -> Option<String> {
    let line = rows.line(row);
    let mut at = 0;
    let cells: Vec<(u16, &str)> = line
        .spans
        .iter()
        .flat_map(|s| unicode::graphemes(&s.content))
        .map(|g| {
            let c = (at, g);
            at += symbol_width(g);
            c
        })
        .collect();
    let is_url = |g: &str| g.bytes().all(url_byte);
    let idx = cells
        .iter()
        .position(|&(s, g)| is_url(g) && (s..s + symbol_width(g)).contains(&column))?;
    let start = cells[..idx]
        .iter()
        .rposition(|&(_, g)| !is_url(g))
        .map_or(0, |i| i + 1);
    let end = cells[idx..]
        .iter()
        .position(|&(_, g)| !is_url(g))
        .map_or(cells.len(), |e| idx + e);
    let mut token: String = cells[start..end].iter().map(|&(_, g)| g).collect();
    let mut offset: usize = cells[start..idx].iter().map(|&(_, g)| g.len()).sum();
    let wrapped = |a, b| {
        rows.line(a).width() >= usize::from(width)
            && rows.src(a).is_some()
            && rows.src(a) == rows.src(b)
    };
    let (mut above, mut open) = (
        row,
        usize::from(cells[start].0) == line.spans.first().map_or(0, Span::width),
    );
    while open && above > 0 && wrapped(above - 1, above) {
        above -= 1;
        let t = content(rows.line(above));
        let len = t
            .bytes()
            .rev()
            .position(|b| !url_byte(b))
            .unwrap_or(t.len());
        token.insert_str(0, &t[t.len() - len..]);
        offset += len;
        open = len == t.len();
    }
    let (mut below, mut open) = (row, end == cells.len());
    while open && wrapped(below, below + 1) {
        below += 1;
        let t = content(rows.line(below));
        let len = t.bytes().position(|b| !url_byte(b)).unwrap_or(t.len());
        token.push_str(&t[..len]);
        open = len == t.len();
    }
    let s = ["https://", "http://"]
        .into_iter()
        .filter_map(|p| token[..token.len().min(offset + p.len())].rfind(p))
        .max()?;
    let mut url = &token[s..];
    loop {
        let cnt = |b| url.bytes().filter(|&x| x == b).count();
        let trim = match url.as_bytes().last() {
            Some(b'.' | b',' | b';' | b':' | b'!' | b'?' | b'\'' | b'*') => true,
            Some(b')') => cnt(b'(') < cnt(b')'),
            Some(b']') => cnt(b'[') < cnt(b']'),
            _ => false,
        };
        if !trim {
            break;
        }
        url = &url[..url.len() - 1];
    }
    let host = url.find("://")? + 3;
    (host < url.len() && offset < s + url.len()).then(|| url.to_owned())
}

const fn url_byte(b: u8) -> bool {
    b.is_ascii_graphic()
        && !matches!(
            b,
            b'"' | b'<' | b'>' | b'\\' | b'^' | b'`' | b'{' | b'|' | b'}'
        )
}

fn shown_title(tool: &ToolCell, collapsed: bool) -> Cow<'_, str> {
    if collapsed && !tool.files.is_empty() {
        return Cow::Owned(
            tool.files
                .iter()
                .map(|p| {
                    p.trim_end_matches('/')
                        .rsplit('/')
                        .next()
                        .filter(|n| !n.is_empty())
                        .unwrap_or(p)
                })
                .collect::<Vec<_>>()
                .join(", "),
        );
    }
    Cow::Borrowed(&tool.title)
}

fn listed(run: &[&ToolCell], collapsed: bool, room: usize) -> String {
    let mut names = Vec::<String>::new();
    for tool in run.iter().rev() {
        let title = shown_title(tool, collapsed);
        let name = esc_inline(title.lines().next().unwrap_or_default());
        if !name.is_empty() && !names.iter().any(|seen| *seen == name) {
            names.push(name.into_owned());
        }
    }
    names.reverse();
    let (mut shown, mut used) = (0, 0);
    while shown < names.len() {
        let piece = unicode::width(&names[names.len() - 1 - shown]) + usize::from(shown > 0) * 2;
        let left = names.len() - shown - 1;
        let count = if left == 0 {
            0
        } else {
            unicode::width(&format!("+{left}, "))
        };
        if shown > 0 && used + piece + count > room {
            break;
        }
        (used, shown) = (used + piece, shown + 1);
    }
    let older = names.len() - shown;
    let prefix = if older == 0 {
        String::new()
    } else {
        format!("+{older}, ")
    };
    unicode::ellipsize(&format!("{prefix}{}", names[older..].join(", ")), room)
}

fn related(a: &ToolCell, b: &ToolCell) -> bool {
    a.name == b.name
        && [a, b].into_iter().all(|t| {
            t.children.is_empty()
                && t.input_body != ToolBody::Diff
                && matches!(t.status, ToolStatus::Running | ToolStatus::Completed)
                && !t.unsuccessful()
        })
}

fn joins(a: &CellKind, b: &CellKind) -> bool {
    matches!((a, b), (CellKind::Tool(a), CellKind::Tool(b)) if a.depth == 0 && b.depth == 0 && a.input.is_empty() && b.input.is_empty() && related(a, b))
}

fn part_text<'a>(kind: &'a CellKind, part: &Part, mode: DisplayMode) -> Option<Cow<'a, str>> {
    match (kind, part) {
        (
            CellKind::User(t)
            | CellKind::Assistant(t)
            | CellKind::Notice(_, t)
            | CellKind::Summary(t)
            | CellKind::Btw { answer: t, .. },
            Part::Text,
        ) => Some(Cow::Borrowed(t)),
        (CellKind::Reasoning(t), Part::Text) => Some(Cow::Borrowed(t.trim())),
        (CellKind::Said(s), Part::Text) => Some(Cow::Borrowed(&s.text)),
        (CellKind::Said(s), Part::Question) => s
            .header
            .as_ref()
            .map(|h| Cow::Owned(h.spans.iter().map(|s| s.content.as_ref()).collect())),
        (CellKind::Btw { question, .. }, Part::Question) => Some(Cow::Borrowed(question)),
        (CellKind::Tool(t), Part::Header(i)) => nth_tool(t, &mut { *i }).map(|t| {
            if t.title.is_empty() {
                Cow::Borrowed(t.name.as_str())
            } else {
                Cow::Owned(format!("{} {}", t.name, t.title))
            }
        }),
        (CellKind::Tool(t), Part::Input(i)) => {
            nth_tool(t, &mut { *i }).map(|t| Cow::Borrowed(t.input.as_str()))
        }
        (CellKind::Tool(t), Part::Output(i)) => nth_tool(t, &mut { *i }).map(|t| {
            Cow::Borrowed(if mode == DisplayMode::Raw && !t.raw_output.is_empty() {
                t.raw_output.as_str()
            } else {
                t.output.as_str()
            })
        }),
        _ => None,
    }
}

fn nth_tool<'a>(tool: &'a ToolCell, rem: &mut usize) -> Option<&'a ToolCell> {
    if *rem == 0 {
        return Some(tool);
    }
    *rem -= 1;
    tool.children.iter().find_map(|c| nth_tool(c, rem))
}

fn lines_around(text: &str, range: Range<usize>) -> Range<usize> {
    let bytes = text.as_bytes();
    let mut end = range.end.min(text.len());
    let start = range.start.min(end);
    while end > start && matches!(bytes[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    let first = memchr::memrchr2(b'\n', b'\r', &bytes[..start]).map_or(0, |i| i + 1);
    let last = memchr::memchr2(b'\n', b'\r', &bytes[end..]).map_or(text.len(), |i| end + i);
    first..last
}

fn line_range(text: &str, line: usize) -> Option<Range<usize>> {
    let bytes = text.as_bytes();
    let mut start = 0;
    for _ in 0..line {
        start += memchr::memchr2(b'\n', b'\r', &bytes[start..])? + 1;
        if bytes[start - 1] == b'\r' && bytes.get(start) == Some(&b'\n') {
            start += 1;
        }
    }
    let end = memchr::memchr2(b'\n', b'\r', &bytes[start..]).map_or(text.len(), |i| start + i);
    Some(start..end)
}

fn marker(theme: &Theme, glyph: Span<'static>) -> (Span<'static>, Span<'static>) {
    if theme.markers() {
        (glyph, Span::raw("  "))
    } else {
        (Span::raw(""), Span::raw(""))
    }
}
