use crate::input::{KeyCode, KeyEvent, KeyModifiers as M};
use crate::ui::{
    buffer::Buffer,
    layout::{Position, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};
use crate::{
    format::normalize_line_endings, history::History, terminal::CursorStyle, theme::Theme, unicode,
    vim::VimEngine,
};
use nanocode_sync::SwapOption;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

pub use crate::vim::{EditorMode, VimMode};

const UNDO_EDITS_MAX: usize = 100;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComposerAction {
    Ignored,
    Edited,
    Moved,
    Submit(String),
}

#[derive(Debug, Default)]
struct ViewCache {
    layout: SwapOption<(usize, Arc<[Range<usize>]>)>,
    width: AtomicUsize,
    view_rows: AtomicUsize,
    scroll: AtomicUsize,
}

impl Clone for ViewCache {
    fn clone(&self) -> Self {
        Self {
            layout: SwapOption::new(self.layout.load_full()),
            width: AtomicUsize::new(self.width.load(Relaxed)),
            view_rows: AtomicUsize::new(self.view_rows.load(Relaxed)),
            scroll: AtomicUsize::new(self.scroll.load(Relaxed)),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Composer {
    pub(crate) text: String,
    pub(crate) cursor: usize,
    pub(crate) anchor: Option<usize>,
    history: History,
    placeholder: String,
    bare: bool,
    pub(crate) preferred_column: Option<usize>,
    undo: Vec<Edit>,
    redo: Vec<Edit>,
    pub(crate) killed: String,
    pub(crate) vim: VimEngine,
    view: ViewCache,
}

#[derive(Clone, Debug)]
struct Edit {
    start: usize,
    removed: String,
    inserted: String,
    cursor_before: usize,
    cursor_after: usize,
    typing: bool,
}

impl Composer {
    #[must_use]
    pub fn new(placeholder: impl Into<String>, history: History) -> Self {
        Self {
            placeholder: placeholder.into(),
            history,
            ..Self::default()
        }
    }

    #[must_use]
    pub const fn bare(mut self, bare: bool) -> Self {
        self.bare = bare;
        self
    }

    const fn prompt(&self) -> (&'static str, &'static str) {
        if self.bare { ("", "") } else { ("› ", "  ") }
    }

    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    #[must_use]
    pub const fn history(&self) -> &History {
        &self.history
    }

    pub const fn history_mut(&mut self) -> &mut History {
        &mut self.history
    }

    pub fn set_placeholder(&mut self, placeholder: impl Into<String>) {
        self.placeholder = placeholder.into();
    }

    pub fn set_text(&mut self, text: impl Into<String>) {
        let text = text.into();
        self.replace(0, self.text.len(), &text, false);
        self.cursor = self.text.len();
        self.vim.reset_to_insert();
    }

    #[must_use]
    pub const fn editor_mode(&self) -> EditorMode {
        match self.vim.mode() {
            Some(_) => EditorMode::Vim,
            None => EditorMode::Emacs,
        }
    }

    pub const fn set_editor_mode(&mut self, mode: EditorMode) {
        self.vim.set_editor_mode(mode);
        self.anchor = None;
    }

    #[must_use]
    pub const fn vim_mode(&self) -> Option<VimMode> {
        self.vim.mode()
    }

    #[must_use]
    pub const fn cursor_style(&self) -> CursorStyle {
        match self.vim.mode() {
            Some(m) => m.cursor_style(),
            None => CursorStyle::Default,
        }
    }

    #[must_use]
    pub const fn vim_captures_escape(&self) -> bool {
        self.vim.captures_escape()
    }

    #[must_use]
    pub const fn vim_normal(&self) -> bool {
        matches!(
            self.vim.mode(),
            Some(VimMode::Normal | VimMode::OperatorPending)
        )
    }

    pub fn take(&mut self) -> String {
        self.cursor = 0;
        self.undo.clear();
        self.redo.clear();
        self.changed();
        self.vim.reset_to_insert();
        self.view.scroll.store(0, Relaxed);
        self.history.reset();
        std::mem::take(&mut self.text)
    }

    pub fn insert_str(&mut self, text: &str) {
        self.replace_selection(&normalize_line_endings(text), false);
    }

    #[must_use]
    pub fn mention(&self, sigil: char) -> Option<(usize, &str)> {
        let before = &self.text[..self.cursor];
        let s = before.trim_end_matches(|c: char| !c.is_whitespace()).len();
        before[s..].strip_prefix(sigil).map(|q| (s, q))
    }

    pub fn replace_before_cursor(&mut self, start: usize, replacement: &str) {
        if start <= self.cursor && self.text.is_char_boundary(start) {
            self.replace(start, self.cursor, replacement, false);
        }
    }

    pub fn paste(&mut self, text: &str) -> ComposerAction {
        self.insert_str(text);
        ComposerAction::Edited
    }

    #[must_use]
    pub fn selection(&self) -> Option<&str> {
        self.selection_range().map(|(s, e)| &self.text[s..e])
    }

    pub fn cut(&mut self) -> Option<String> {
        let (s, e) = self.selection_range()?;
        let text = self.text[s..e].to_owned();
        self.replace(s, e, "", false);
        Some(text)
    }

    pub fn select_all(&mut self) -> ComposerAction {
        if self.text.is_empty() {
            return ComposerAction::Ignored;
        }
        self.anchor = Some(0);
        self.cursor = self.text.len();
        self.end_typing();
        ComposerAction::Moved
    }

    pub fn clear_selection(&mut self) -> bool {
        self.selection_range().is_some() && self.anchor.take().is_some()
    }

    #[must_use]
    pub fn overflows(&self) -> bool {
        let w = self.view.width.load(Relaxed);
        self.rows(if w == 0 { usize::MAX } else { w }).len() > self.view.view_rows.load(Relaxed)
    }

    pub fn undo(&mut self) -> ComposerAction {
        self.step_history(true)
    }

    pub fn redo(&mut self) -> ComposerAction {
        self.step_history(false)
    }

    fn step_history(&mut self, undo: bool) -> ComposerAction {
        let Some(mut e) = (if undo { &mut self.undo } else { &mut self.redo }).pop() else {
            return ComposerAction::Ignored;
        };
        let (exp, repl, cur) = if undo {
            (&e.inserted, &e.removed, e.cursor_before)
        } else {
            (&e.removed, &e.inserted, e.cursor_after)
        };
        let rng = e.start..e.start + exp.len();
        assert_eq!(self.text.get(rng.clone()), Some(exp.as_str()));
        self.text.replace_range(rng, repl);
        self.cursor = cur;
        self.changed();
        e.typing = false;
        (if undo { &mut self.redo } else { &mut self.undo }).push(e);
        ComposerAction::Edited
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ComposerAction {
        use ComposerAction::*;
        use KeyCode::*;
        if let Some(action) = crate::vim::handle_key(self, key) {
            return action;
        }
        let m = key.modifiers;
        let (sup, ctrl, alt, shift) = (
            m.contains(M::SUPER),
            m.contains(M::CONTROL),
            m.contains(M::ALT),
            m.contains(M::SHIFT),
        );
        let (cur, len) = (self.cursor, self.text.len());
        let (ls, le) = line_bounds(&self.text, cur);
        match (key.code, sup, ctrl, alt) {
            (Char('Z'), true, _, _) => self.redo(),
            (Char('z'), true, _, _) if shift => self.redo(),
            (Char('z'), true, _, _) | (Char('_' | '7'), false, true, _) => self.undo(),
            (Char('-'), false, true, _) if shift => self.undo(),
            (Char('a'), true, _, _) => self.select_all(),
            (Backspace, true, _, _) | (Char('u'), false, true, _) => self.kill_line(false),
            (Delete, true, _, _) | (Char('k'), false, true, _) => self.kill_line(true),
            (Left, true, _, _) | (Char('a'), false, true, _) | (Home, false, false, _) => {
                self.move_to(shift, ls)
            }
            (Right, true, _, _) | (Char('e'), false, true, _) | (End, false, false, _) => {
                self.move_to(shift, le)
            }
            (Up, true, _, _) | (Home, false, true, _) => self.move_to(shift, 0),
            (Down, true, _, _) | (End, false, true, _) => self.move_to(shift, len),
            (_, true, _, _) => Ignored,
            (Enter, _, _, a) if a || shift => self.insert_nl(),
            (Char('j'), _, true, _) => self.insert_nl(),
            (Enter, _, _, _) => self.enter(),
            (Char('y'), _, true, _) if !self.killed.is_empty() => {
                let k = self.killed.clone();
                self.replace_selection(&k, false);
                self.edited()
            }
            (Char('n'), _, true, _) if self.history.is_browsing() => self.history_step(false),
            (Char('b'), _, true, _) => self.move_to(shift, prev_grapheme(&self.text, cur)),
            (Char('f'), _, true, _) => self.move_to(shift, next_grapheme(&self.text, cur)),
            (Char('b'), _, false, true) | (Left, _, true, _) | (Left, _, false, true) => {
                self.move_to(shift, self.word_bound(false, false))
            }
            (Char('f'), _, false, true) | (Right, _, true, _) | (Right, _, false, true) => {
                self.move_to(shift, self.word_bound(true, false))
            }
            (Char('w'), _, true, _) => {
                let s = self.text[ls..cur]
                    .trim_end_matches(|c: char| c.is_ascii_whitespace())
                    .trim_end_matches(|c: char| !c.is_ascii_whitespace())
                    .len();
                self.remove_range(ls + s, cur, true)
            }
            (Backspace, _, true, _) | (Backspace, _, false, true) => {
                self.remove_range(self.word_bound(false, false), cur, false)
            }
            (Char('h'), _, true, _) | (Backspace, _, false, false) => {
                self.remove_range(prev_grapheme(&self.text, cur), cur, false)
            }
            (Char('d'), _, true, _) | (Delete, _, false, false) => {
                self.remove_range(cur, next_grapheme(&self.text, cur), false)
            }
            (Char('d'), _, false, true) | (Delete, _, true, _) | (Delete, _, false, true) => {
                self.remove_range(cur, self.word_bound(true, true), false)
            }
            (Char(ch), _, false, _) => {
                self.replace_selection(ch.encode_utf8(&mut [0; 4]), true);
                self.edited()
            }
            (Tab, _, false, false) => {
                self.replace_selection("    ", false);
                self.edited()
            }
            (Left | Right, _, false, false) => {
                let fwd = key.code == Right;
                let t = match self.selection_range() {
                    Some((s, e)) if !shift => [s, e][usize::from(fwd)],
                    _ if fwd => next_grapheme(&self.text, cur),
                    _ => prev_grapheme(&self.text, cur),
                };
                self.move_to(shift, t)
            }
            (Up, _, _, true) => self.move_to(shift, prev_paragraph(&self.text, cur)),
            (Down, _, _, true) => self.move_to(shift, next_paragraph(&self.text, cur)),
            (Up | Down | PageUp | PageDown, _, _, _) => {
                let up = matches!(key.code, Up | PageUp);
                let page = matches!(key.code, PageUp | PageDown);
                let vr = self.view.view_rows.load(Relaxed);
                let (step, edge) = (if page { vr.max(1) } else { 1 }, if up { 0 } else { len });
                if !page && self.history.is_browsing() && !shift {
                    self.history_step(up)
                } else if self.move_rows(up, step, shift) {
                    Moved
                } else if page || shift || cur != edge {
                    self.move_to(shift, edge)
                } else if up {
                    self.history_step(true)
                } else {
                    Ignored
                }
            }
            _ => Ignored,
        }
    }

    pub(crate) fn enter(&mut self) -> ComposerAction {
        if self.selection_range().is_none() && self.text[..self.cursor].ends_with('\\') {
            self.replace(self.cursor - 1, self.cursor, "\n", false);
            return self.edited();
        }
        if self.text.trim().is_empty() {
            return ComposerAction::Ignored;
        }
        let text = self.take();
        self.history.push(text.clone());
        ComposerAction::Submit(text)
    }

    fn insert_nl(&mut self) -> ComposerAction {
        self.insert_str("\n");
        self.edited()
    }

    const fn edited(&mut self) -> ComposerAction {
        self.preferred_column = None;
        ComposerAction::Edited
    }

    fn move_to(&mut self, select: bool, target: usize) -> ComposerAction {
        self.start_motion(select);
        self.cursor = target;
        self.preferred_column = None;
        ComposerAction::Moved
    }

    fn start_motion(&mut self, select: bool) {
        self.anchor = select.then(|| self.anchor.unwrap_or(self.cursor));
        self.end_typing();
    }

    pub(crate) fn end_typing(&mut self) {
        if let Some(last) = self.undo.last_mut() {
            last.typing = false;
        }
    }

    fn selection_range(&self) -> Option<(usize, usize)> {
        match self.vim.mode() {
            Some(VimMode::Visual) => return crate::vim::visual_span(self, false),
            Some(VimMode::VisualLine) => return crate::vim::visual_span(self, true),
            _ => {}
        }
        let a = self.anchor?;
        assert!(a <= self.text.len());
        (a != self.cursor).then(|| (a.min(self.cursor), a.max(self.cursor)))
    }

    pub(crate) fn set_cursor(&mut self, offset: usize) {
        assert!(offset <= self.text.len() && self.text.is_char_boundary(offset));
        self.cursor = offset;
    }

    pub(crate) fn replace(&mut self, start: usize, end: usize, ins: &str, typing: bool) {
        assert!(start <= end && end <= self.text.len());
        if self.text[start..end] == *ins {
            return;
        }
        let cursor_before = self.cursor;
        let removed = self.text[start..end].to_owned();
        self.text.replace_range(start..end, ins);
        self.cursor = start + ins.len();
        self.changed();
        self.redo.clear();
        if let Some(last) = self.undo.last_mut()
            && typing
            && removed.is_empty()
            && last.typing
            && last.cursor_after == cursor_before
            && last.start + last.inserted.len() == start
            && !last.inserted.ends_with(char::is_whitespace)
        {
            last.inserted.push_str(ins);
            last.cursor_after = self.cursor;
            return;
        }
        if self.undo.len() == UNDO_EDITS_MAX {
            self.undo.remove(0);
        }
        self.undo.push(Edit {
            start,
            removed,
            inserted: ins.to_owned(),
            cursor_before,
            cursor_after: self.cursor,
            typing,
        });
    }

    fn changed(&mut self) {
        self.view.layout.store(None);
        self.anchor = None;
        self.preferred_column = None;
    }

    fn replace_selection(&mut self, inserted: &str, typing: bool) {
        let (s, e) = self.selection_range().unwrap_or((self.cursor, self.cursor));
        self.replace(s, e, inserted, typing);
    }

    fn remove_range(&mut self, start: usize, end: usize, save_kill: bool) -> ComposerAction {
        let (s, e) = self.selection_range().unwrap_or((start, end));
        if s == e {
            return ComposerAction::Ignored;
        }
        if save_kill {
            self.killed = self.text[s..e].to_owned();
        }
        self.replace(s, e, "", false);
        self.edited()
    }

    fn kill_line(&mut self, to_end: bool) -> ComposerAction {
        let (c, (ls, le)) = (self.cursor, line_bounds(&self.text, self.cursor));
        let (s, e) = if to_end {
            (c, le + usize::from(le == c && le < self.text.len()))
        } else {
            (ls - usize::from(ls == c && ls > 0), c)
        };
        self.remove_range(s, e, true)
    }

    fn word_bound(&self, fwd: bool, word_first: bool) -> usize {
        let a = |c: char| (c.is_alphanumeric() || c == '_') == word_first;
        let b = |c: char| (c.is_alphanumeric() || c == '_') != word_first;
        let (t, c) = (&self.text, self.cursor);
        if fwd {
            t.len() - t[c..].trim_start_matches(a).trim_start_matches(b).len()
        } else {
            t[..c].trim_end_matches(a).trim_end_matches(b).len()
        }
    }

    fn move_rows(&mut self, up: bool, count: usize, select: bool) -> bool {
        let w = self.view.width.load(Relaxed);
        let rows = self.rows(if w == 0 { usize::MAX } else { w });
        let (row, _) = self.cursor_cell(&rows);
        let target = if up {
            row.saturating_sub(count)
        } else {
            (row + count).min(rows.len() - 1)
        };
        if target == row {
            return false;
        }
        let col = self
            .preferred_column
            .unwrap_or_else(|| unicode::width(&self.text[rows[row].start..self.cursor]));
        self.start_motion(select);
        let (dest, mut acc) = (&rows[target], 0);
        let wrap = rows.get(target + 1).is_some_and(|n| n.start == dest.end);
        let end = if wrap {
            prev_grapheme(&self.text, dest.end)
        } else {
            dest.end
        };
        self.cursor = unicode::grapheme_indices(&self.text[dest.clone()])
            .find_map(|(o, g)| {
                acc += unicode::width(g);
                (acc > col).then_some(dest.start + o)
            })
            .unwrap_or(end);
        self.preferred_column = Some(col);
        true
    }

    fn history_step(&mut self, up: bool) -> ComposerAction {
        let e = if up {
            self.history.older(&self.text)
        } else {
            self.history.newer()
        };
        let Some(entry) = e.map(str::to_owned) else {
            return ComposerAction::Ignored;
        };
        self.text = entry;
        self.cursor = self.text.len();
        self.undo.clear();
        self.redo.clear();
        self.changed();
        ComposerAction::Edited
    }

    fn rows(&self, width: usize) -> Arc<[Range<usize>]> {
        if let Some(c) = self.view.layout.load_full()
            && c.0 == width
        {
            return Arc::clone(&c.1);
        }
        let cap = width.saturating_sub(unicode::width(self.prompt().0)).max(1);
        let (mut rows, mut ls) = (Vec::new(), 0);
        for line in self.text.split('\n') {
            if crate::text::ascii_prefix(line, false) == line.len() {
                for s in (0..line.len().max(1)).step_by(cap) {
                    rows.push(ls + s..ls + (s + cap).min(line.len()));
                }
            } else {
                let (mut rs, mut rw) = (ls, 0);
                for (i, g) in unicode::grapheme_indices(line) {
                    let gw = unicode::width(g);
                    if rw + gw > cap && rw > 0 {
                        rows.push(rs..ls + i);
                        (rs, rw) = (ls + i, 0);
                    }
                    rw += gw;
                }
                rows.push(rs..ls + line.len());
            }
            ls += line.len() + 1;
        }
        let rows: Arc<[Range<usize>]> = rows.into();
        self.view
            .layout
            .store(Some(Arc::new((width, Arc::clone(&rows)))));
        rows
    }

    fn cursor_cell(&self, rows: &[Range<usize>]) -> (usize, usize) {
        let (cur, pw) = (self.cursor, unicode::width(self.prompt().0));
        rows.iter()
            .enumerate()
            .find(|(i, r)| {
                r.start <= cur
                    && (cur < r.end
                        || cur == r.end && rows.get(i + 1).is_none_or(|n| n.start != cur))
            })
            .map_or((0, pw), |(i, r)| {
                (i, pw + unicode::width(&self.text[r.start..cur]))
            })
    }

    #[must_use]
    pub fn height(&self, width: u16) -> u16 {
        let _span =
            nanocode_trace::info_span!("tui.composer.layout", width, text.bytes = self.text.len())
                .entered();
        self.view.width.store(usize::from(width), Relaxed);
        u16::try_from(self.rows(usize::from(width)).len()).unwrap_or(u16::MAX)
    }

    pub fn render(
        &self,
        area: Rect,
        buf: &mut Buffer,
        theme: &Theme,
        active: bool,
    ) -> Option<Position> {
        let _span = nanocode_trace::info_span!(
            "tui.composer.render",
            width = area.width,
            height = area.height,
            text.bytes = self.text.len(),
            active
        )
        .entered();
        if area.width == 0 || area.height == 0 {
            return None;
        }
        let (w, vis) = (usize::from(area.width), usize::from(area.height));
        self.view.width.store(w, Relaxed);
        self.view.view_rows.store(vis, Relaxed);
        let (p0, p1) = self.prompt();
        let fg = if active {
            theme.accent()
        } else {
            theme.muted()
        };
        let p_st = Style::default().fg(fg).add_modifier(Modifier::BOLD);
        if self.text.is_empty() {
            self.view.scroll.store(0, Relaxed);
            let muted = Style::default().fg(theme.muted());
            let line = Line::from(vec![
                Span::styled(p0, p_st),
                Span::styled(self.placeholder.clone(), muted),
            ]);
            Paragraph::new(line).render(area, buf);
            return active.then(|| Position::new(area.x + unicode::width(p0) as u16, area.y));
        }
        let rows = self.rows(w);
        let (crow, ccol) = self.cursor_cell(&rows);
        let sc = &self.view.scroll;
        let max_off = rows.len().saturating_sub(vis);
        let off = sc
            .load(Relaxed)
            .min(max_off)
            .clamp(crow.saturating_sub(vis - 1), crow);
        sc.store(off, Relaxed);
        let (t_st, sel) = (Style::default().fg(theme.text()), self.selection_range());
        let s_st = t_st.add_modifier(Modifier::REVERSED);
        let lines: Vec<_> = rows[off..(off + vis).min(rows.len())]
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let pre = if i + off == 0 {
                    Span::styled(p0, p_st)
                } else {
                    Span::raw(p1)
                };
                let (s, e) = sel.map_or((r.end, r.end), |(a, b)| {
                    (a.clamp(r.start, r.end), b.clamp(r.start, r.end))
                });
                let mut spans = vec![pre];
                for (seg, st) in [(r.start..s, t_st), (s..e, s_st), (e..r.end, t_st)] {
                    if !seg.is_empty() {
                        spans.push(Span::styled(self.text[seg].to_owned(), st));
                    }
                }
                Line::from(spans)
            })
            .collect();
        Paragraph::new(lines).render(area, buf);
        let col = u16::try_from(ccol).unwrap_or(u16::MAX).min(area.width - 1);
        let dy = u16::try_from(crow - off).unwrap_or(0);
        active.then(|| Position::new(area.x + col, area.y + dy))
    }
}

pub(crate) fn prev_grapheme(text: &str, offset: usize) -> usize {
    unicode::grapheme_indices(&text[..offset])
        .next_back()
        .map_or(0, |(i, _)| i)
}

pub(crate) fn next_grapheme(text: &str, offset: usize) -> usize {
    unicode::graphemes(&text[offset..])
        .next()
        .map_or(text.len(), |g| offset + g.len())
}

pub(crate) fn line_start_at(text: &str, offset: usize) -> usize {
    text[..offset].rfind('\n').map_or(0, |i| i + 1)
}

pub(crate) fn line_end_at(text: &str, offset: usize) -> usize {
    text[offset..].find('\n').map_or(text.len(), |i| offset + i)
}

pub(crate) fn line_bounds(text: &str, offset: usize) -> (usize, usize) {
    (line_start_at(text, offset), line_end_at(text, offset))
}

fn is_blank(text: &str, ls: usize) -> bool {
    text[ls..line_end_at(text, ls)]
        .bytes()
        .all(|b| matches!(b, b' ' | b'\t' | b'\r'))
}

fn para_head(text: &str, mut line: usize) -> Option<usize> {
    while is_blank(text, line) {
        line = line_start_at(text, line.checked_sub(1)?);
    }
    while let Some(prev) = line.checked_sub(1).map(|e| line_start_at(text, e))
        && !is_blank(text, prev)
    {
        line = prev;
    }
    Some(line)
}

pub(crate) fn prev_paragraph(text: &str, cursor: usize) -> usize {
    let Some(s) = para_head(text, line_start_at(text, cursor)) else {
        return 0;
    };
    if cursor > s {
        return s;
    }
    s.checked_sub(1)
        .and_then(|e| para_head(text, line_start_at(text, e)))
        .unwrap_or(0)
}

pub(crate) fn next_paragraph(text: &str, cursor: usize) -> usize {
    let (mut line, mut blank) = (line_start_at(text, cursor), false);
    while line < text.len() {
        let end = line_end_at(text, line);
        let lb = is_blank(text, line);
        if blank && !lb {
            return line;
        }
        blank |= lb;
        line = (end + 1).min(text.len());
    }
    text.len()
}
