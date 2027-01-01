use crate::composer::{
    Composer, ComposerAction,
    ComposerAction::{Edited, Ignored, Moved},
    line_bounds, line_end_at, line_start_at, next_grapheme, next_paragraph, prev_grapheme,
    prev_paragraph,
};
use crate::input::{KeyCode, KeyCode::*, KeyEvent, KeyModifiers as M};
use crate::terminal::CursorStyle;
use crate::unicode;

const COUNT_MAX: u32 = 10_000;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum EditorMode {
    #[default]
    Emacs,
    Vim,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VimMode {
    Insert,
    Normal,
    Visual,
    VisualLine,
    OperatorPending,
}

impl VimMode {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Insert => "INSERT",
            Self::Normal | Self::OperatorPending => "NORMAL",
            Self::Visual => "VISUAL",
            Self::VisualLine => "V-LINE",
        }
    }

    #[must_use]
    pub const fn cursor_style(self) -> CursorStyle {
        match self {
            Self::Insert => CursorStyle::Bar,
            Self::Normal | Self::Visual | Self::VisualLine => CursorStyle::Block,
            Self::OperatorPending => CursorStyle::Underline,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Operator {
    Delete,
    Change,
    Yank,
}

const fn op_of(ch: char) -> Option<Operator> {
    match ch {
        'd' => Some(Operator::Delete),
        'c' => Some(Operator::Change),
        'y' => Some(Operator::Yank),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Pending {
    G,
    Replace,
    TextObject(bool),
    Find(bool, bool),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Mode {
    Insert,
    Normal,
    Operator(Operator, Option<u32>),
    Visual(bool),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Repeat {
    DeleteChar(bool, u32),
    DeleteLines(u32),
    ReplaceChar(char, u32),
    ToggleCase(u32),
    JoinLines(u32),
    Put(bool),
    DeleteMotion(Motion, u32),
    DeleteTextObject(bool, char),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Motion {
    Horiz(bool),
    Vert(bool),
    LineStart,
    FirstNonBlank,
    LineEnd,
    Word(u8, bool),
    DocLine(bool),
    Para(bool),
    MatchBracket,
    Find(bool, bool, char),
}

#[derive(Clone, Debug, Default)]
pub(crate) struct VimEngine {
    mode: Option<Mode>,
    count: Option<u32>,
    pending: Option<Pending>,
    last_find: Option<(bool, bool, char)>,
    last_repeat: Option<Repeat>,
    register_linewise: bool,
}

impl VimEngine {
    const fn set(&mut self, mode: Option<Mode>) {
        self.mode = mode;
        self.count = None;
        self.pending = None;
    }

    pub(crate) const fn set_editor_mode(&mut self, mode: EditorMode) {
        self.set(match mode {
            EditorMode::Vim => Some(Mode::Insert),
            EditorMode::Emacs => None,
        });
    }

    pub(crate) const fn mode(&self) -> Option<VimMode> {
        let Some(m) = self.mode else { return None };
        Some(match m {
            Mode::Insert => VimMode::Insert,
            Mode::Normal => VimMode::Normal,
            Mode::Operator(..) => VimMode::OperatorPending,
            Mode::Visual(false) => VimMode::Visual,
            Mode::Visual(true) => VimMode::VisualLine,
        })
    }

    pub(crate) const fn reset_to_insert(&mut self) {
        if self.mode.is_some() {
            self.set(Some(Mode::Insert));
        }
    }

    pub(crate) const fn captures_escape(&self) -> bool {
        match self.mode {
            None => false,
            Some(Mode::Normal) => self.count.is_some() || self.pending.is_some(),
            Some(_) => true,
        }
    }

    const fn cancel_pending(&mut self) {
        self.count = None;
        self.pending = None;
        if matches!(self.mode, Some(Mode::Operator(..))) {
            self.mode = Some(Mode::Normal);
        }
    }
}

pub(crate) fn handle_key(c: &mut Composer, key: KeyEvent) -> Option<ComposerAction> {
    let mode = c.vim.mode?;
    let ctrl = key.modifiers.contains(M::CONTROL);
    let esc = key.code == Esc || (key.code == Char('[') && ctrl);
    if mode == Mode::Insert {
        return esc.then(|| {
            switch_mode(c, false, true);
            Moved
        });
    }
    Some(step(c, mode, key, ctrl, esc))
}

fn step(c: &mut Composer, mode: Mode, key: KeyEvent, ctrl: bool, esc: bool) -> ComposerAction {
    use Mode::{Normal, Operator as Op, Visual};
    use Operator::*;
    if esc || (ctrl && matches!(mode, Op(..))) {
        match mode {
            Normal if !c.vim.captures_escape() => return Ignored,
            Visual(_) => switch_mode(c, false, false),
            _ => c.vim.set(Some(Normal)),
        }
        return Moved;
    }
    if ctrl {
        if mode == Normal {
            c.vim.set(Some(Normal));
            if key.code == Char('r') {
                let a = c.redo();
                clamp_normal_cursor(c);
                return a;
            }
        }
        return Ignored;
    }
    let alt = key.modifiers.contains(M::ALT);
    if mode == Normal && (alt || key.code == Enter && key.modifiers.contains(M::SHIFT)) {
        if key.code != Enter {
            return Ignored;
        }
        switch_mode(c, true, false);
        c.insert_str("\n");
        return Edited;
    }
    if let Some(pending) = c.vim.pending.take() {
        let Char(ch) = key.code else {
            c.vim.cancel_pending();
            return Ignored;
        };
        return match pending {
            Pending::Replace => {
                let n = c.vim.count.take().unwrap_or(1);
                do_repeat(c, Repeat::ReplaceChar(ch, n))
            }
            Pending::TextObject(around) => {
                c.vim.cancel_pending();
                let Some((s, e)) = text_object_range(&c.text, c.cursor, around, ch) else {
                    return Ignored;
                };
                match mode {
                    Op(op, _) => {
                        if op == Delete {
                            c.vim.last_repeat = Some(Repeat::DeleteTextObject(around, ch));
                        }
                        apply_op(c, op, (s, e, false))
                    }
                    Visual(_) => {
                        c.anchor = Some(s);
                        c.set_cursor(if e > s { prev_grapheme(&c.text, e) } else { s });
                        Moved
                    }
                    _ => Ignored,
                }
            }
            Pending::G if ch == 'g' => finish_motion(c, mode, Motion::DocLine(true)),
            Pending::Find(fwd, till) => {
                c.vim.last_find = Some((fwd, till, ch));
                finish_motion(c, mode, Motion::Find(fwd, till, ch))
            }
            _ => {
                c.vim.cancel_pending();
                Ignored
            }
        };
    }
    match (mode, key.code) {
        (Normal, Enter) => c.enter(),
        (Normal, Char(ch @ ('i' | 'I' | 'a' | 'A' | 'o' | 'O'))) => {
            let (ls, le) = line_bounds(&c.text, c.cursor);
            let nl = matches!(ch, 'o' | 'O');
            let pos = match ch {
                'i' => c.cursor,
                'I' => first_non_blank(&c.text, ls),
                'a' => step_graphemes(&c.text, c.cursor, true, 1).0,
                'A' | 'o' => le,
                _ => ls,
            };
            c.set_cursor(pos);
            if nl {
                c.insert_str("\n");
                if ch == 'O' {
                    c.set_cursor(pos);
                }
            }
            switch_mode(c, true, false);
            if nl { Edited } else { Moved }
        }
        (Normal | Visual(_), Char(ch @ ('v' | 'V'))) => {
            let want = ch == 'V';
            if mode == Visual(want) {
                switch_mode(c, false, false);
            } else {
                if mode == Normal {
                    c.anchor = Some(c.cursor);
                }
                c.vim.set(Some(Visual(want)));
            }
            Moved
        }
        (Normal, Char('r')) => {
            c.vim.pending = Some(Pending::Replace);
            Moved
        }
        (Normal, Char(ch)) if op_of(ch).is_some() => {
            let outer = c.vim.count.take();
            c.vim.mode = Some(Op(op_of(ch).unwrap(), outer));
            Moved
        }
        (Op(op, outer), Char(ch)) if op_of(ch) == Some(op) => {
            let lines = mul_count(outer, c.vim.count.take()).unwrap_or(1);
            if op == Delete {
                c.vim.last_repeat = Some(Repeat::DeleteLines(lines));
            }
            apply_op(c, op, line_span(&c.text, c.cursor, lines))
        }
        (Visual(_), Char('o')) => {
            if let Some(a) = c.anchor.replace(c.cursor) {
                c.set_cursor(a);
            }
            Moved
        }
        (Visual(lw), Char(ch @ ('d' | 'x' | 'c' | 's' | 'y'))) => {
            let op = match ch {
                'd' | 'x' => Delete,
                'c' | 's' => Change,
                _ => Yank,
            };
            let Some((s, e)) = visual_span(c, lw) else {
                switch_mode(c, false, false);
                return Ignored;
            };
            c.clear_selection();
            apply_op(c, op, (s, e, lw))
        }
        (_, Char(d @ '0'..='9')) => {
            let n = c.vim.count.unwrap_or(0);
            if n > 0 || d != '0' {
                c.vim.count = Some((n * 10 + (d as u32 - b'0' as u32)).min(COUNT_MAX));
                Moved
            } else {
                finish_motion(c, mode, Motion::LineStart)
            }
        }
        (Op(..) | Visual(_), Char(ch @ ('i' | 'a'))) => {
            c.vim.pending = Some(Pending::TextObject(ch == 'a'));
            Moved
        }
        (_, Char('g')) => {
            c.vim.pending = Some(Pending::G);
            Moved
        }
        (_, Char(ch @ ('f' | 'F' | 't' | 'T'))) => {
            c.vim.pending = Some(Pending::Find(
                matches!(ch, 'f' | 't'),
                matches!(ch, 't' | 'T'),
            ));
            Moved
        }
        (_, Char(ch @ (';' | ','))) => {
            if let Some((fwd, till, target)) = c.vim.last_find {
                finish_motion(c, mode, Motion::Find(fwd ^ (ch == ','), till, target))
            } else {
                if !matches!(mode, Visual(_)) {
                    c.vim.set(Some(Normal));
                }
                Ignored
            }
        }
        (_, code) if simple_motion(code).is_some() => {
            finish_motion(c, mode, simple_motion(code).unwrap())
        }
        (Normal, code) => {
            let n = c.vim.count.take().unwrap_or(1);
            match code {
                Char(ch @ ('x' | 'X')) => do_repeat(c, Repeat::DeleteChar(ch == 'x', n)),
                Char('s') => {
                    let a = run_repeat(c, Repeat::DeleteChar(true, n));
                    switch_mode(c, true, false);
                    a
                }
                Char('S') => apply_op(c, Change, line_span(&c.text, c.cursor, n)),
                Char(ch @ ('D' | 'C' | 'Y')) => {
                    let op = match ch {
                        'D' => Delete,
                        'C' => Change,
                        _ => Yank,
                    };
                    motion_op(c, op, Motion::LineEnd, Some(1))
                }
                Char('~') => do_repeat(c, Repeat::ToggleCase(n)),
                Char('J') => do_repeat(c, Repeat::JoinLines(n)),
                Char(ch @ ('p' | 'P')) => do_repeat(c, Repeat::Put(ch == 'p')),
                Char('u') => {
                    let a = c.undo();
                    clamp_normal_cursor(c);
                    a
                }
                Char('.') => c.vim.last_repeat.map_or(Ignored, |a| run_repeat(c, a)),
                _ => Ignored,
            }
        }
        (Op(..), _) => {
            c.vim.set(Some(Normal));
            Ignored
        }
        _ => Ignored,
    }
}

fn switch_mode(c: &mut Composer, insert: bool, back_step: bool) {
    c.clear_selection();
    c.end_typing();
    if insert {
        c.vim.reset_to_insert();
        return;
    }
    if back_step && c.cursor > line_start_at(&c.text, c.cursor) {
        c.set_cursor(prev_grapheme(&c.text, c.cursor));
    }
    clamp_normal_cursor(c);
    c.vim.set(Some(Mode::Normal));
}

fn clamp_normal_cursor(c: &mut Composer) {
    let (s, e) = line_bounds(&c.text, c.cursor);
    if e > s && c.cursor >= e {
        c.set_cursor(prev_grapheme(&c.text, e));
    }
}

fn mul_count(a: Option<u32>, b: Option<u32>) -> Option<u32> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.saturating_mul(y).min(COUNT_MAX)),
        (x, y) => x.or(y),
    }
}

const fn simple_motion(code: KeyCode) -> Option<Motion> {
    use Motion::*;
    match code {
        Char('h') | Left => Some(Horiz(false)),
        Char('l') | Right => Some(Horiz(true)),
        Char('k') | Up => Some(Vert(true)),
        Char('j') | Down => Some(Vert(false)),
        Char('^') => Some(FirstNonBlank),
        Char('$') | End => Some(LineEnd),
        Home => Some(LineStart),
        Char('w') => Some(Word(0, false)),
        Char('W') => Some(Word(0, true)),
        Char('b') => Some(Word(1, false)),
        Char('B') => Some(Word(1, true)),
        Char('e') => Some(Word(2, false)),
        Char('E') => Some(Word(2, true)),
        Char('G') => Some(DocLine(false)),
        Char('{') => Some(Para(true)),
        Char('}') => Some(Para(false)),
        Char('%') => Some(MatchBracket),
        _ => None,
    }
}

fn finish_motion(c: &mut Composer, mode: Mode, m: Motion) -> ComposerAction {
    let count = c.vim.count.take();
    match mode {
        Mode::Operator(op, outer) => {
            c.vim.mode = Some(Mode::Normal);
            motion_op(c, op, m, mul_count(outer, count))
        }
        Mode::Normal | Mode::Visual(_) => {
            let Some(target) = resolve_motion(c, m, count, false) else {
                return Ignored;
            };
            c.set_cursor(target);
            if !matches!(m, Motion::Vert(_)) {
                c.preferred_column = None;
            }
            clamp_normal_cursor(c);
            Moved
        }
        Mode::Insert => Ignored,
    }
}

fn motion_op(c: &mut Composer, op: Operator, m: Motion, count: Option<u32>) -> ComposerAction {
    use Motion::*;
    let start = c.cursor;
    let Some(target) = resolve_motion(c, m, count, op == Operator::Change) else {
        return Ignored;
    };
    let (lo, mut hi) = (start.min(target), start.max(target));
    let span = if matches!(m, Vert(_) | DocLine(_) | Para(_)) {
        (line_start_at(&c.text, lo), line_end_at(&c.text, hi), true)
    } else {
        if matches!(m, LineEnd | Word(2, _) | MatchBracket | Find(true, _, _))
            && c.text.as_bytes().get(hi).is_some_and(|&b| b != b'\n')
        {
            hi = next_grapheme(&c.text, hi);
        }
        (lo, hi, false)
    };
    if op == Operator::Delete {
        c.vim.last_repeat = Some(Repeat::DeleteMotion(m, count.unwrap_or(1)));
    }
    apply_op(c, op, span)
}

pub(crate) fn visual_span(c: &Composer, lw: bool) -> Option<(usize, usize)> {
    let a = c.anchor?;
    let (lo, hi) = (a.min(c.cursor), a.max(c.cursor));
    if lw {
        return Some((line_start_at(&c.text, lo), line_end_at(&c.text, hi)));
    }
    if c.text.is_empty() {
        return None;
    }
    let e = if c.text.as_bytes().get(hi).is_some_and(|&x| x != b'\n') {
        next_grapheme(&c.text, hi)
    } else {
        hi
    };
    Some((lo, e))
}

fn apply_op(c: &mut Composer, op: Operator, (s, e, lw): (usize, usize, bool)) -> ComposerAction {
    use Operator::*;
    assert!(s <= e && e <= c.text.len());
    c.killed = c.text[s..e].to_owned();
    c.vim.register_linewise = lw;
    if op == Yank {
        c.set_cursor(s);
        switch_mode(c, false, false);
        return Moved;
    }
    let (ds, de) = match (op == Delete && lw, c.text.as_bytes().get(e), s > 0) {
        (true, Some(&b'\n'), _) => (s, e + 1),
        (true, _, true) if c.text.as_bytes()[s - 1] == b'\n' => (s - 1, e),
        _ => (s, e),
    };
    if ds < de {
        c.replace(ds, de, "", false);
    } else if op == Change {
        c.set_cursor(s);
    }
    switch_mode(c, op == Change, false);
    Edited
}

fn do_repeat(c: &mut Composer, action: Repeat) -> ComposerAction {
    c.vim.last_repeat = Some(action);
    run_repeat(c, action)
}

fn run_repeat(c: &mut Composer, action: Repeat) -> ComposerAction {
    match action {
        Repeat::DeleteChar(fwd, n) => {
            let (other, _) = step_graphemes(&c.text, c.cursor, fwd, n as usize);
            let (s, e) = (c.cursor.min(other), c.cursor.max(other));
            return if s == e {
                Ignored
            } else {
                apply_op(c, Operator::Delete, (s, e, false))
            };
        }
        Repeat::DeleteLines(n) => {
            return apply_op(c, Operator::Delete, line_span(&c.text, c.cursor, n));
        }
        Repeat::DeleteMotion(m, n) => return motion_op(c, Operator::Delete, m, Some(n)),
        Repeat::DeleteTextObject(around, obj) => {
            return text_object_range(&c.text, c.cursor, around, obj).map_or(Ignored, |(s, e)| {
                apply_op(c, Operator::Delete, (s, e, false))
            });
        }
        Repeat::ReplaceChar(ch, n) => {
            let (s, (e, m)) = (
                c.cursor,
                step_graphemes(&c.text, c.cursor, true, n as usize),
            );
            if m < n as usize || s == e {
                return Ignored;
            }
            c.replace(s, e, &ch.to_string().repeat(m), false);
            c.set_cursor(prev_grapheme(&c.text, c.cursor));
        }
        Repeat::ToggleCase(n) => {
            let (s, (e, _)) = (
                c.cursor,
                step_graphemes(&c.text, c.cursor, true, n as usize),
            );
            if s == e {
                return Ignored;
            }
            let mut f = String::with_capacity(e - s);
            for ch in c.text[s..e].chars() {
                match (ch.is_lowercase(), ch.is_uppercase()) {
                    (true, _) => f.extend(ch.to_uppercase()),
                    (_, true) => f.extend(ch.to_lowercase()),
                    _ => f.push(ch),
                }
            }
            c.replace(s, e, &f, false);
        }
        Repeat::JoinLines(n) => {
            let mut any = false;
            for _ in 0..n.max(1) {
                let (ls, e) = line_bounds(&c.text, c.cursor);
                if e >= c.text.len() {
                    break;
                }
                let next = first_non_blank(&c.text, e + 1);
                let sp = e > ls
                    && !c.text[..e].ends_with(' ')
                    && c.text.as_bytes().get(next).is_some_and(|&b| b != b'\n');
                c.replace(e, next, if sp { " " } else { "" }, false);
                c.set_cursor(e);
                any = true;
            }
            if !any {
                return Ignored;
            }
        }
        Repeat::Put(after) => {
            if c.killed.is_empty() {
                return Ignored;
            }
            let text = c.killed.clone();
            let (ls, le) = line_bounds(&c.text, c.cursor);
            if c.vim.register_linewise {
                let (pos, ins, line) = if after {
                    (le, format!("\n{text}"), le + 1)
                } else {
                    (ls, format!("{text}\n"), ls)
                };
                c.replace(pos, pos, &ins, false);
                c.set_cursor(first_non_blank(&c.text, line));
            } else {
                let at = if after {
                    step_graphemes(&c.text, c.cursor, true, 1).0
                } else {
                    c.cursor
                };
                c.replace(at, at, &text, false);
                if c.cursor > at {
                    c.set_cursor(prev_grapheme(&c.text, c.cursor));
                }
            }
        }
    }
    clamp_normal_cursor(c);
    Edited
}

fn step_graphemes(text: &str, mut pos: usize, fwd: bool, count: usize) -> (usize, usize) {
    let (ls, le) = line_bounds(text, pos);
    let (lim, step): (usize, fn(&str, usize) -> usize) = if fwd {
        (le, next_grapheme)
    } else {
        (ls, prev_grapheme)
    };
    let mut n = 0;
    while n < count && pos != lim {
        pos = step(text, pos);
        n += 1;
    }
    (pos, n)
}

fn resolve_motion(c: &mut Composer, m: Motion, count: Option<u32>, change: bool) -> Option<usize> {
    use Motion::*;
    let n = count.unwrap_or(1) as usize;
    let (text, cur) = (&c.text, c.cursor);
    match m {
        Horiz(fwd) => Some(step_graphemes(text, cur, fwd, n).0),
        Vert(up) => move_logical_lines(c, up, n),
        LineStart => Some(line_start_at(text, cur)),
        FirstNonBlank => Some(first_non_blank(text, line_start_at(text, cur))),
        LineEnd => {
            let (s, e) = line_bounds(text, cur);
            Some(if e > s { prev_grapheme(text, e) } else { s })
        }
        Word(kind, big) => Some(word_move(text, cur, n, kind, big, change)),
        DocLine(top) => Some(first_non_blank(
            text,
            match count {
                Some(l) if l <= 1 => 0,
                Some(l) => memchr::memchr_iter(b'\n', text.as_bytes())
                    .nth(l as usize - 2)
                    .map_or_else(|| line_start_at(text, text.len()), |i| i + 1),
                None if top => 0,
                None => line_start_at(text, text.len()),
            },
        )),
        Para(up) => Some((0..n).fold(cur, |p, _| {
            if up {
                prev_paragraph(text, p)
            } else {
                next_paragraph(text, p)
            }
        })),
        MatchBracket => match_bracket(text, cur),
        Find(fwd, till, ch) => {
            let (ls, le) = line_bounds(text, cur);
            let nth = n.checked_sub(1)?;
            let pos = if fwd {
                let s = if cur < le {
                    next_grapheme(text, cur)
                } else {
                    le
                };
                s + text[s..le].match_indices(ch).nth(nth)?.0
            } else {
                ls + text[ls..cur].rmatch_indices(ch).nth(nth)?.0
            };
            Some(match (till, fwd) {
                (false, _) => pos,
                (true, true) => prev_grapheme(text, pos),
                (true, false) => next_grapheme(text, pos),
            })
        }
    }
}

fn move_logical_lines(c: &mut Composer, up: bool, count: usize) -> Option<usize> {
    let text = &c.text;
    let cur = line_start_at(text, c.cursor);
    let target = (0..count).fold(cur, |pos, _| match up {
        true => pos.checked_sub(1).map_or(pos, |p| line_start_at(text, p)),
        false => {
            let e = line_end_at(text, pos);
            if e < text.len() { e + 1 } else { pos }
        }
    });
    if target == cur {
        return None;
    }
    let col = c
        .preferred_column
        .unwrap_or_else(|| unicode::width(&text[cur..c.cursor]));
    let (mut w, mut off) = (0, 0);
    for (i, g) in unicode::grapheme_indices(&text[target..line_end_at(text, target)]) {
        off = i;
        if w >= col {
            break;
        }
        w += unicode::width(g);
    }
    c.preferred_column = Some(col);
    Some(target + off)
}

fn line_span(text: &str, cursor: usize, count: u32) -> (usize, usize, bool) {
    let (s, e) = line_bounds(text, cursor);
    let e = (1..count).fold(e, |e, _| line_end_at(text, (e + 1).min(text.len())));
    (s, e, true)
}

fn classify(ch: char, big: bool) -> u8 {
    match ch {
        c if c.is_whitespace() => 0,
        c if big || c.is_alphanumeric() || c == '_' => 1,
        _ => 2,
    }
}

fn skip_cls(text: &str, pos: usize, fwd: bool, big: bool, cls: u8) -> usize {
    let p = |c: char| classify(c, big) == cls;
    if fwd {
        text.len() - text[pos..].trim_start_matches(p).len()
    } else {
        text[..pos].trim_end_matches(p).len()
    }
}

fn word_move(text: &str, mut pos: usize, count: usize, kind: u8, big: bool, change: bool) -> usize {
    for step in 0..count {
        match kind {
            0 => {
                let Some(first) = text[pos..].chars().next() else {
                    return text.len();
                };
                let cls = classify(first, big);
                if cls != 0 {
                    pos = skip_cls(text, pos, true, big, cls);
                    if change && step + 1 == count {
                        return pos;
                    }
                }
                pos = skip_cls(text, pos, true, big, 0);
            }
            1 => {
                pos = skip_cls(text, pos, false, big, 0);
                let Some(ch) = text[..pos].chars().next_back() else {
                    return 0;
                };
                pos = skip_cls(text, pos, false, big, classify(ch, big));
            }
            _ if pos >= text.len() => return text.len(),
            _ => {
                pos = skip_cls(text, next_grapheme(text, pos), true, big, 0);
                let Some(ch) = text[pos..].chars().next() else {
                    return prev_grapheme(text, text.len());
                };
                let end = skip_cls(text, pos, true, big, classify(ch, big));
                pos = text[..end]
                    .chars()
                    .next_back()
                    .map_or(pos, |c| end - c.len_utf8());
            }
        }
    }
    pos
}

fn scan_match(
    mut iter: impl Iterator<Item = (usize, char)>,
    inc: char,
    dec: char,
) -> Option<usize> {
    let mut depth = 0_usize;
    iter.find_map(|(off, ch)| match ch {
        c if c == inc => {
            depth += 1;
            None
        }
        c if c == dec => {
            depth -= 1;
            (depth == 0).then_some(off)
        }
        _ => None,
    })
}

fn match_bracket(text: &str, cur: usize) -> Option<usize> {
    let (off, ch) = text[cur..line_end_at(text, cur)]
        .char_indices()
        .find(|&(_, c)| matches!(c, '(' | ')' | '[' | ']' | '{' | '}'))?;
    let s = cur + off;
    let (o, cl) = match ch {
        '(' | ')' => ('(', ')'),
        '[' | ']' => ('[', ']'),
        _ => ('{', '}'),
    };
    if ch == o {
        scan_match(text[s..].char_indices(), o, cl).map(|x| s + x)
    } else {
        scan_match(text[..=s].char_indices().rev(), cl, o)
    }
}

fn text_object_range(text: &str, cur: usize, around: bool, obj: char) -> Option<(usize, usize)> {
    let pad = usize::from(around);
    match obj {
        'w' | 'W' => {
            let big = obj == 'W';
            let cls = classify(text.get(cur..)?.chars().next()?, big);
            let (mut s, mut e) = (
                skip_cls(text, cur, false, big, cls),
                skip_cls(text, cur, true, big, cls),
            );
            if around && cls != 0 {
                let ws = |c: char| c != '\n' && c.is_whitespace();
                let after = text.len() - text[e..].trim_start_matches(ws).len();
                if after > e {
                    e = after;
                } else {
                    s = text[..s].trim_end_matches(ws).len();
                }
            }
            Some((s, e))
        }
        '"' | '\'' | '`' => {
            let (ls, le) = line_bounds(text, cur);
            let mut it = text[ls..le].match_indices(obj).map(|(o, _)| ls + o);
            while let (Some(o), Some(cl)) = (it.next(), it.next()) {
                if cur <= cl {
                    return Some((o + 1 - pad, cl + pad));
                }
            }
            None
        }
        _ => {
            let (open, close) = match obj {
                '(' | ')' | 'b' => ('(', ')'),
                '[' | ']' => ('[', ']'),
                '{' | '}' | 'B' => ('{', '}'),
                '<' | '>' => ('<', '>'),
                _ => return None,
            };
            let back = text[..next_grapheme(text, cur)]
                .char_indices()
                .rev()
                .filter(|&(o, ch)| !(ch == close && o == cur));
            let s = scan_match(
                std::iter::once((usize::MAX, close)).chain(back),
                close,
                open,
            )?;
            let e = s + scan_match(text[s..].char_indices(), open, close)?;
            Some((s + 1 - pad, e + pad))
        }
    }
}

fn first_non_blank(text: &str, ls: usize) -> usize {
    text[ls..line_end_at(text, ls)]
        .find(|c| !matches!(c, ' ' | '\t'))
        .map_or(ls, |o| ls + o)
}
