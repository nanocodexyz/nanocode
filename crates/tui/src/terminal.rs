use std::{
    collections::BTreeMap,
    io::{self, Stdout, Write, stdout},
    panic,
    sync::{
        Once, OnceLock,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
};

use crate::input::{MouseButton, MouseEvent, MouseEventKind};
use crate::selection::Selection;
use crate::ui::{
    buffer::{Buffer, Cell},
    layout::{Position, Rect},
    style::Color,
    text::Line,
    widgets::Widget,
};

pub mod ansi;
#[cfg(windows)]
#[path = "terminal/console.rs"]
mod device;
#[cfg(unix)]
mod device;

#[cfg(unix)]
pub(crate) use device::readable_now;
pub use device::{Tty, disable_raw_mode, enable_raw_mode, raw_mode_enabled, size, tty};

static ACTIVE: AtomicBool = AtomicBool::new(false);
static MODES: AtomicU8 = AtomicU8::new(0);
static REPAINT: AtomicBool = AtomicBool::new(false);
static PANIC_HOOK: Once = Once::new();
pub(crate) static PROGRAM_STATUS: AtomicBool = AtomicBool::new(false);
static CURSOR_STYLED: AtomicBool = AtomicBool::new(false);

const MOUSE: u8 = 1;
const KEYBOARD: u8 = 2;
const ALTERNATE: u8 = 4;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CursorStyle {
    #[default]
    Default,
    Block,
    Underline,
    Bar,
}

#[derive(Clone, Copy, Debug)]
pub struct TerminalOptions {
    pub mouse_capture: bool,
    pub keyboard_enhancement: bool,
    pub alternate_screen: bool,
    pub notifications: Notifications,
}

impl Default for TerminalOptions {
    fn default() -> Self {
        Self {
            mouse_capture: true,
            keyboard_enhancement: true,
            alternate_screen: true,
            notifications: Notifications::Auto,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Notifications {
    #[default]
    Auto,
    Osc9,
    Osc777,
    Bell,
    Off,
}

pub struct Canvas<'a> {
    area: Rect,
    buffer: &'a mut Buffer,
    cursor: Option<Position>,
    cursor_style: CursorStyle,
    regions: &'a mut Vec<Rect>,
    spinners: &'a mut Vec<Position>,
    scrollback: &'a mut Vec<Line<'static>>,
}

impl Canvas<'_> {
    #[must_use]
    pub const fn area(&self) -> Rect {
        self.area
    }

    pub const fn buffer_mut(&mut self) -> &mut Buffer {
        self.buffer
    }

    pub fn set_cursor_position(&mut self, position: impl Into<Position>) {
        self.cursor = Some(position.into());
    }

    pub const fn set_cursor_style(&mut self, style: CursorStyle) {
        self.cursor_style = style;
    }

    pub fn selectable(&mut self, area: Rect) {
        self.regions.push(area.intersection(self.area));
    }

    pub fn spinner(&mut self, position: Position) {
        if self.area.contains(position) {
            self.spinners.push(position);
        }
    }

    pub fn scrollback(&mut self, lines: Vec<Line<'static>>) {
        self.scrollback.extend(lines);
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FrameStats {
    pub frames: u64,
    pub skipped: u64,
    pub full_repaints: u64,
    pub bytes: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProgramStatus {
    Idle,
    Working,
    Done,
    Blocked(Blocker),
    Error,
}

#[derive(Debug, Eq, PartialEq)]
pub struct ProgramStatusRecord {
    status: ProgramStatus,
    title: String,
    message: String,
}

impl ProgramStatusRecord {
    pub fn new(status: ProgramStatus, title: &str, message: &str) -> Self {
        use crate::format::sanitize_terminal_text_inline;
        Self {
            status,
            title: sanitize_terminal_text_inline(title).into_owned(),
            message: sanitize_terminal_text_inline(message).into_owned(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Blocker {
    Auth,
    Hand,
}

#[derive(Clone, Copy, Debug)]
pub enum ProgramResume<'a> {
    Command { argv: &'a [String], cwd: &'a str },
    Clear,
}

#[derive(Debug)]
pub enum SelectionEvent {
    Ignored,
    Changed,
    Copied(String),
    Failed(io::Error),
}

pub struct TerminalSession {
    output: Stdout,
    previous: Buffer,
    current: Buffer,
    stale: bool,
    cursor: Option<Position>,
    cursor_style: CursorStyle,
    bytes: Vec<u8>,
    truecolor: bool,
    monochrome: bool,
    stats: FrameStats,
    options: TerminalOptions,
    phase: Phase,
    regions: Vec<Rect>,
    spinners: Vec<Position>,
    selection: Option<Selection>,
    changed: Vec<usize>,
    scrollback: Vec<Line<'static>>,
    status: Option<(String, ProgramStatusRecord)>,
    status_children: BTreeMap<String, ProgramStatusRecord>,
    attention: ProgramStatus,
    focused: bool,
    window_title: Option<String>,
}

impl TerminalSession {
    pub fn enter(options: TerminalOptions) -> io::Result<Self> {
        install_panic_hook();
        enable_raw_mode()?;
        let mut output = stdout();
        let started = activate(&mut output, modes(options)).and_then(|()| {
            if options.alternate_screen {
                Ok(())
            } else {
                let (_, rows) = size()?;
                execute(&mut output, &vec![b'\n'; usize::from(rows)])
            }
        });
        if let Err(error) = started {
            restore(&mut output);
            return Err(error);
        }
        Ok(Self {
            output,
            previous: Buffer::empty(Rect::default()),
            current: Buffer::empty(Rect::default()),
            stale: true,
            cursor: None,
            cursor_style: CursorStyle::Default,
            bytes: Vec::new(),
            truecolor: truecolor(),
            monochrome: no_color(),
            stats: FrameStats::default(),
            options,
            phase: Phase::Active,
            regions: Vec::new(),
            spinners: Vec::new(),
            selection: None,
            changed: Vec::new(),
            scrollback: Vec::new(),
            status: None,
            status_children: BTreeMap::new(),
            attention: ProgramStatus::Idle,
            focused: true,
            window_title: None,
        })
    }

    #[must_use]
    pub const fn options(&self) -> TerminalOptions {
        self.options
    }

    pub fn draw(&mut self, render: impl FnOnce(&mut Canvas<'_>)) -> io::Result<()> {
        let (columns, rows) = size()?;
        let span = nanocode_trace::info_span!(
            "tui.terminal.draw",
            width = columns,
            height = rows,
            repaint = nanocode_trace::field::Empty,
            frame.skipped = false,
            frame.bytes = nanocode_trace::field::Empty,
            frame.changed_cells = nanocode_trace::field::Empty
        );
        let _entered = span.enter();
        self.take_repaint();
        let area = Rect::new(0, 0, columns, rows);
        if area != self.previous.area {
            self.stale = true;
            self.selection = None;
        }
        if area == self.current.area {
            self.current.reset();
        } else {
            self.current = Buffer::empty(area);
        }
        span.record("repaint", self.stale);
        self.regions.clear();
        self.regions.push(area);
        self.spinners.clear();
        let mut canvas = Canvas {
            area,
            buffer: &mut self.current,
            cursor: None,
            cursor_style: CursorStyle::Default,
            regions: &mut self.regions,
            spinners: &mut self.spinners,
            scrollback: &mut self.scrollback,
        };
        render(&mut canvas);
        let cursor = canvas.cursor.filter(|p| area.contains(*p));
        let cursor_style = canvas.cursor_style;
        if cursor_style != CursorStyle::Default {
            CURSOR_STYLED.store(true, Ordering::Release);
        }
        let mut lead = Vec::new();
        if !self.scrollback.is_empty() {
            scroll_off(
                &mut lead,
                &self.scrollback,
                area,
                self.monochrome,
                self.truecolor,
            );
            shift(&mut self.previous, self.scrollback.len());
            self.scrollback.clear();
            self.selection = None;
        }
        if let Some(selection) = &self.selection {
            selection.paint(&mut self.current);
        }
        apply_color_profile(&mut self.current, self.monochrome, self.truecolor);
        let diff_encode = nanocode_trace::info_span!("tui.terminal.diff_encode").entered();
        let scroll = (!self.stale)
            .then(|| scroll(&mut self.previous, &self.current, &mut self.changed))
            .flatten();
        let encoded = if self.stale {
            encode_frame(
                &mut self.bytes,
                &lead,
                &self.current,
                area,
                true,
                scroll,
                (cursor, self.cursor),
                (cursor_style, self.cursor_style),
                self.monochrome,
                self.current.blank_diff_iter(),
            )
        } else {
            let w = usize::from(area.width);
            encode_frame(
                &mut self.bytes,
                &lead,
                &self.current,
                area,
                false,
                scroll,
                (cursor, self.cursor),
                (cursor_style, self.cursor_style),
                self.monochrome,
                self.changed
                    .iter()
                    .flat_map(|&y| self.previous.diff_range(&self.current, y * w..(y + 1) * w)),
            )
        };
        let Some(changed_cells) = encoded else {
            span.record("frame.changed_cells", 0);
            span.record("frame.skipped", true);
            self.stats.skipped += 1;
            std::mem::swap(&mut self.previous, &mut self.current);
            return Ok(());
        };
        span.record("frame.changed_cells", changed_cells);
        drop(diff_encode);
        span.record("frame.bytes", self.bytes.len());
        nanocode_trace::info_span!("tui.terminal.write", bytes = self.bytes.len())
            .in_scope(|| execute(&mut self.output, &self.bytes))?;
        self.stats.frames += 1;
        self.stats.bytes += self.bytes.len() as u64;
        if self.stale {
            self.stats.full_repaints += 1;
        }
        self.stale = false;
        self.cursor = cursor;
        self.cursor_style = cursor_style;
        std::mem::swap(&mut self.previous, &mut self.current);
        Ok(())
    }

    pub fn animate(&mut self, spinner: &str) -> io::Result<bool> {
        self.take_repaint();
        if self.stale || self.phase != Phase::Active || self.spinners.is_empty() {
            return Ok(false);
        }
        let (columns, rows) = size()?;
        if Rect::new(0, 0, columns, rows) != self.previous.area {
            return Ok(false);
        }
        let span = nanocode_trace::info_span!(
            "tui.terminal.animate",
            cells = self.spinners.len(),
            frame.bytes = nanocode_trace::field::Empty
        );
        let _entered = span.enter();
        for &pos in &self.spinners {
            if let Some(cell) = self.previous.cell_mut(pos) {
                cell.set_symbol(spinner);
            }
        }
        self.bytes.clear();
        self.bytes
            .extend_from_slice(ansi::BEGIN_SYNCHRONIZED_UPDATE.as_bytes());
        let previous = &self.previous;
        let synchronized = ansi::draw(
            &mut self.bytes,
            previous,
            self.spinners
                .iter()
                .filter_map(|p| previous.cell(*p).map(|c| (p.x, p.y, c))),
            self.monochrome,
        );
        if let Some(pos) = self.cursor {
            ansi::move_to(&mut self.bytes, pos.x, pos.y);
        }
        finish(&mut self.bytes, synchronized);
        span.record("frame.bytes", self.bytes.len());
        execute(&mut self.output, &self.bytes)?;
        self.stats.frames += 1;
        self.stats.bytes += self.bytes.len() as u64;
        Ok(true)
    }

    #[must_use]
    pub const fn stats(&self) -> FrameStats {
        self.stats
    }

    pub const fn clear(&mut self) -> io::Result<()> {
        self.stale = true;
        Ok(())
    }

    pub fn close(mut self, lines: &[Line<'_>]) -> io::Result<()> {
        if self.phase != Phase::Active || self.options.alternate_screen {
            return Ok(());
        }
        let (columns, rows) = size()?;
        let kept = lines.len().min(usize::from(rows.saturating_sub(1)));
        let (scrolled, kept) = lines.split_at(lines.len() - kept);
        self.bytes.clear();
        self.bytes
            .extend_from_slice(ansi::BEGIN_SYNCHRONIZED_UPDATE.as_bytes());
        scroll_off(
            &mut self.bytes,
            scrolled,
            Rect::new(0, 0, columns, rows),
            self.monochrome,
            self.truecolor,
        );
        paint(
            &mut self.bytes,
            kept,
            columns,
            self.monochrome,
            self.truecolor,
        );
        ansi::move_to(&mut self.bytes, 0, kept.len() as u16);
        self.bytes.extend_from_slice(ansi::CLEAR_BELOW.as_bytes());
        self.bytes
            .extend_from_slice(ansi::END_SYNCHRONIZED_UPDATE.as_bytes());
        execute(&mut self.output, &self.bytes)
    }

    pub fn suspend(&mut self) -> io::Result<()> {
        if self.phase == Phase::Active {
            let stops = pause_stops()?;
            restore(&mut self.output);
            self.phase = Phase::Suspended { stops };
            self.selection = None;
            self.status = None;
            self.status_children.clear();
        }
        Ok(())
    }

    pub fn resume(&mut self) -> io::Result<()> {
        if let Phase::Suspended { stops } = self.phase {
            if stops {
                resume_stops()?;
            }
            enable_raw_mode()?;
            activate(&mut self.output, modes(self.options))?;
            self.stale = true;
            self.cursor = None;
            self.cursor_style = CursorStyle::Default;
            self.phase = Phase::Active;
        }
        Ok(())
    }

    pub const fn set_notifications(&mut self, notifications: Notifications) {
        self.options.notifications = notifications;
    }

    pub fn set_mouse_capture(&mut self, enabled: bool) -> io::Result<()> {
        if enabled == self.options.mouse_capture {
            return Ok(());
        }
        self.options.mouse_capture = enabled;
        if enabled {
            execute(&mut self.output, ansi::ENABLE_MOUSE_CAPTURE.as_bytes())?;
            MODES.fetch_or(MOUSE, Ordering::AcqRel);
        } else {
            execute(&mut self.output, ansi::DISABLE_MOUSE_CAPTURE.as_bytes())?;
            MODES.fetch_and(!MOUSE, Ordering::AcqRel);
            self.selection = None;
        }
        Ok(())
    }

    pub fn select(&mut self, mouse: MouseEvent) -> SelectionEvent {
        let pos = Position::new(mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let visible = self.selection.as_ref().is_some_and(Selection::active);
                let mut screen = self.previous.clone();
                if let Some(sel) = &self.selection {
                    sel.highlight(&mut screen);
                }
                self.selection = Selection::begin(&self.regions, pos, screen);
                if visible {
                    SelectionEvent::Changed
                } else {
                    SelectionEvent::Ignored
                }
            }
            MouseEventKind::Drag(MouseButton::Left)
                if self.selection.as_mut().is_some_and(|s| s.extend(pos)) =>
            {
                SelectionEvent::Changed
            }
            MouseEventKind::Up(_) => match self.selection.take() {
                Some(sel) if sel.active() => {
                    let text = sel.text();
                    if text.is_empty() {
                        SelectionEvent::Changed
                    } else {
                        match self.copy(&text) {
                            Ok(()) => SelectionEvent::Copied(text),
                            Err(err) => SelectionEvent::Failed(err),
                        }
                    }
                }
                _ => SelectionEvent::Ignored,
            },
            MouseEventKind::Moved => match self.selection.take() {
                Some(sel) if sel.active() => SelectionEvent::Changed,
                _ => SelectionEvent::Ignored,
            },
            _ => SelectionEvent::Ignored,
        }
    }

    pub fn copy(&mut self, text: &str) -> io::Result<()> {
        #[cfg(target_os = "macos")]
        if !["SSH_TTY", "SSH_CONNECTION", "SSH_CLIENT"]
            .into_iter()
            .any(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty()))
        {
            use std::process::{Command, Stdio};
            let mut child = Command::new("pbcopy")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()?;
            let written = child
                .stdin
                .take()
                .expect("pbcopy stdin")
                .write_all(text.as_bytes());
            let output = child.wait_with_output()?;
            if !output.status.success() {
                return Err(io::Error::other(format!(
                    "pbcopy exited with {}: {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                )));
            }
            return written;
        }
        let mut bytes = Vec::new();
        ansi::copy_to_clipboard(&mut bytes, text);
        execute(&mut self.output, &bytes)
    }

    pub fn report_status(
        &mut self,
        app: &str,
        status: ProgramStatus,
        title: Option<&str>,
    ) -> io::Result<()> {
        self.report_status_with_message(app, status, ansi::reportable_title(title), "")
    }

    pub fn supports_program_status(&self) -> bool {
        self.phase == Phase::Active && PROGRAM_STATUS.load(Ordering::Acquire)
    }

    pub fn report_status_with_message(
        &mut self,
        app: &str,
        status: ProgramStatus,
        title: Option<&str>,
        message: &str,
    ) -> io::Result<()> {
        if !self.supports_program_status() {
            return Ok(());
        }
        self.take_repaint();
        let record = ProgramStatusRecord::new(status, title.unwrap_or_default(), message);
        if self
            .status
            .as_ref()
            .is_some_and(|(a, r)| a == app && *r == record)
        {
            return Ok(());
        }
        let mut bytes = Vec::new();
        ansi::program_status(&mut bytes, ansi::StatusAddress::Root(app), &record);
        execute(&mut self.output, &bytes)?;
        self.status = Some((app.to_owned(), record));
        Ok(())
    }

    pub fn report_status_children(
        &mut self,
        mut children: BTreeMap<String, ProgramStatusRecord>,
    ) -> io::Result<()> {
        if !self.supports_program_status() {
            return Ok(());
        }
        self.take_repaint();
        children.retain(|id, record| ansi::reportable_status_child(id, record));
        if children.len() >= ansi::PROGRAM_STATUS_MAX_RECORDS {
            nanocode_trace::warn!(
                target: "nanocode", children = children.len(),
                limit = ansi::PROGRAM_STATUS_MAX_RECORDS - 1,
                "OSC 7501 child record limit exceeded"
            );
            children = children
                .into_iter()
                .take(ansi::PROGRAM_STATUS_MAX_RECORDS - 1)
                .collect();
        }
        let cleared_ancestor = |id: &str| {
            id.match_indices('/').any(|(sep, _)| {
                id.get(..sep).is_some_and(|anc| {
                    self.status_children.contains_key(anc) && !children.contains_key(anc)
                })
            })
        };
        let mut bytes = Vec::new();
        for id in self.status_children.keys() {
            if !children.contains_key(id) && !cleared_ancestor(id) {
                ansi::clear_status_child(&mut bytes, id);
            }
        }
        for (id, record) in &children {
            if self.status_children.get(id) != Some(record) || cleared_ancestor(id) {
                ansi::program_status(&mut bytes, ansi::StatusAddress::Child(id), record);
            }
        }
        if !bytes.is_empty() {
            execute(&mut self.output, &bytes)?;
        }
        self.status_children = children;
        Ok(())
    }

    pub fn set_window_title(&mut self, title: &str) -> io::Result<()> {
        if title.is_empty()
            || title.chars().any(char::is_control)
            || self.window_title.as_deref() == Some(title)
        {
            return Ok(());
        }
        self.window_title = Some(title.to_owned());
        execute(&mut self.output, format!("\x1b]2;{title}\x07").as_bytes())
    }

    pub const fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
    }

    pub fn notify(
        &mut self,
        app: &str,
        status: ProgramStatus,
        title: Option<&str>,
    ) -> io::Result<()> {
        let previous = std::mem::replace(&mut self.attention, status);
        if previous == status
            || self.focused
            || matches!(status, ProgramStatus::Idle | ProgramStatus::Working)
        {
            return Ok(());
        }
        let alert = match self.options.notifications {
            Notifications::Off => return Ok(()),
            Notifications::Auto
                if self.supports_program_status()
                    && std::env::var("TERM_PROGRAM").as_deref() == Ok("rex") =>
            {
                return Ok(());
            }
            Notifications::Auto => auto_alert(),
            Notifications::Osc9 => Alert::Osc9,
            Notifications::Osc777 => Alert::Osc777,
            Notifications::Bell => Alert::Bell,
        };
        let mut bytes = Vec::new();
        ansi::notification(&mut bytes, alert, app, status, title);
        execute(&mut self.output, &bytes)
    }

    pub fn report_resume(&mut self, token: &str, resume: ProgramResume<'_>) -> io::Result<()> {
        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_secs();
        let mut bytes = Vec::new();
        ansi::program_resume(&mut bytes, token, std::process::id(), time, resume);
        execute(&mut self.output, &bytes)
    }

    #[must_use]
    pub const fn mouse_capture(&self) -> bool {
        self.options.mouse_capture
    }

    #[must_use]
    pub const fn truecolor(&self) -> bool {
        self.truecolor
    }

    fn take_repaint(&mut self) {
        if REPAINT.swap(false, Ordering::AcqRel) {
            self.stale = true;
            self.cursor = None;
            self.cursor_style = CursorStyle::Default;
            self.status = None;
            self.status_children.clear();
            self.window_title = None;
        }
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        if self.phase == Phase::Active {
            restore(&mut self.output);
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Scroll {
    top: u16,
    bottom: u16,
    lines: u16,
    up: bool,
}

#[allow(clippy::too_many_arguments)]
fn encode_frame<'cell>(
    bytes: &mut Vec<u8>,
    lead: &[u8],
    screen: &Buffer,
    area: Rect,
    stale: bool,
    scroll: Option<Scroll>,
    (cursor, shown): (Option<Position>, Option<Position>),
    (cursor_style, shown_style): (CursorStyle, CursorStyle),
    monochrome: bool,
    updates: impl Iterator<Item = (u16, u16, &'cell Cell)>,
) -> Option<usize> {
    let mut changed_cells = 0;
    let mut updates = updates.inspect(|_| changed_cells += 1).peekable();
    let has_updates = updates.peek().is_some();
    let style_changed =
        cursor_style != shown_style || (stale && cursor_style != CursorStyle::Default);
    if !stale
        && lead.is_empty()
        && scroll.is_none()
        && !has_updates
        && cursor == shown
        && !style_changed
    {
        return None;
    }
    bytes.clear();
    bytes.extend_from_slice(ansi::BEGIN_SYNCHRONIZED_UPDATE.as_bytes());
    bytes.extend_from_slice(lead);
    if stale {
        bytes.extend_from_slice(ansi::RESET_ATTRIBUTES.as_bytes());
        for row in area.top()..area.bottom() {
            ansi::move_to(bytes, 0, row);
            bytes.extend_from_slice(ansi::CLEAR_LINE.as_bytes());
        }
    }
    if let Some(s) = scroll {
        ansi::scroll(bytes, s.top, s.bottom, s.lines, s.up);
    }
    let rows = has_updates && ansi::draw(bytes, screen, updates, monochrome);
    if style_changed {
        bytes.extend_from_slice(ansi::cursor_style(cursor_style).as_bytes());
    }
    match cursor {
        Some(pos) => {
            ansi::move_to(bytes, pos.x, pos.y);
            if shown.is_none() {
                bytes.extend_from_slice(ansi::SHOW_CURSOR.as_bytes());
            }
        }
        None if shown.is_some() => bytes.extend_from_slice(ansi::HIDE_CURSOR.as_bytes()),
        None => {}
    }
    finish(bytes, stale || !lead.is_empty() || scroll.is_some() || rows);
    Some(changed_cells)
}

fn finish(bytes: &mut Vec<u8>, synchronized: bool) {
    if synchronized {
        bytes.extend_from_slice(ansi::END_SYNCHRONIZED_UPDATE.as_bytes());
    } else {
        bytes.drain(..ansi::BEGIN_SYNCHRONIZED_UPDATE.len());
    }
}

fn scroll(previous: &mut Buffer, current: &Buffer, changed: &mut Vec<usize>) -> Option<Scroll> {
    changed.clear();
    let width = usize::from(current.area.width);
    let rows = previous.content.len().checked_div(width)?;
    changed.extend((0..rows).filter(|&y| row(previous, width, y) != row(current, width, y)));
    let top = *changed.first()?;
    let bottom = *changed.last()? + 1;
    let span = bottom - top;
    let misses = changed.len();
    let mut best = (span - misses, None);
    for lines in 1..misses {
        for up in [true, false] {
            let (first, last) = if up {
                ((top + lines, top), (bottom - 1, bottom - 1 - lines))
            } else {
                ((top, top + lines), (bottom - 1 - lines, bottom - 1))
            };
            if row(previous, width, first.0) == row(current, width, first.1)
                || row(previous, width, last.0) == row(current, width, last.1)
            {
                let kept = span
                    - lines
                    - (top..bottom - lines)
                        .filter(|&y| {
                            let (f, t) = if up { (y + lines, y) } else { (y, y + lines) };
                            row(previous, width, f) != row(current, width, t)
                        })
                        .take(misses)
                        .count();
                if kept > best.0 {
                    best = (kept, Some((lines, up)));
                }
            }
        }
    }
    let (lines, up) = best.1?;
    let region = &mut previous.content[top * width..bottom * width];
    let blank = if up {
        region.rotate_left(lines * width);
        (span - lines) * width..span * width
    } else {
        region.rotate_right(lines * width);
        0..lines * width
    };
    region[blank].fill(Cell::EMPTY);
    changed.clear();
    changed.extend((top..bottom).filter(|&y| row(previous, width, y) != row(current, width, y)));
    Some(Scroll {
        top: top as u16,
        bottom: bottom as u16,
        lines: lines as u16,
        up,
    })
}

fn scroll_off(bytes: &mut Vec<u8>, lines: &[Line<'_>], area: Rect, mono: bool, tc: bool) {
    if area.is_empty() {
        return;
    }
    for chunk in lines.chunks(usize::from(area.height)) {
        paint(bytes, chunk, area.width, mono, tc);
        ansi::move_to(bytes, 0, area.height - 1);
        bytes.resize(bytes.len() + chunk.len(), b'\n');
    }
}

fn paint(bytes: &mut Vec<u8>, lines: &[Line<'_>], width: u16, mono: bool, tc: bool) {
    let height = lines.len() as u16;
    let mut buffer = Buffer::empty(Rect::new(0, 0, width, height));
    bytes.extend_from_slice(ansi::RESET_ATTRIBUTES.as_bytes());
    for (y, line) in (0..height).zip(lines) {
        ansi::move_to(bytes, 0, y);
        bytes.extend_from_slice(ansi::CLEAR_LINE.as_bytes());
        line.render(Rect::new(0, y, width, 1), &mut buffer);
    }
    apply_color_profile(&mut buffer, mono, tc);
    ansi::draw(bytes, &buffer, buffer.blank_diff_iter(), mono);
}

fn apply_color_profile(buffer: &mut Buffer, mono: bool, tc: bool) {
    if mono {
        for cell in &mut buffer.content {
            (cell.fg, cell.bg) = (Color::Reset, Color::Reset);
        }
    } else if !tc {
        let (mut fg, mut bg) = (None, None);
        for cell in &mut buffer.content {
            if let Color::Rgb(r, g, b) = cell.fg {
                cell.fg = indexed_color(&mut fg, r, g, b);
            }
            if let Color::Rgb(r, g, b) = cell.bg {
                cell.bg = indexed_color(&mut bg, r, g, b);
            }
        }
    }
}

fn shift(buffer: &mut Buffer, lines: usize) {
    let length = buffer.content.len();
    let moved = lines
        .saturating_mul(usize::from(buffer.area.width))
        .min(length);
    buffer.content.rotate_left(moved);
    buffer.content[length - moved..].fill(Cell::EMPTY);
}

fn row(buffer: &Buffer, width: usize, y: usize) -> &[Cell] {
    &buffer.content[y * width..(y + 1) * width]
}

fn execute(output: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    output.write_all(bytes)?;
    output.flush()
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Alert {
    Osc9,
    Osc777,
    Bell,
}

fn auto_alert() -> Alert {
    let program = std::env::var("TERM_PROGRAM").unwrap_or_default();
    let term = std::env::var("TERM").unwrap_or_default();
    if PROGRAM_STATUS.load(Ordering::Acquire) || program == "ghostty" || term == "xterm-ghostty" {
        Alert::Osc777
    } else if ["iTerm.app", "WezTerm", "WarpTerminal"].contains(&program.as_str())
        || term == "xterm-kitty"
    {
        Alert::Osc9
    } else {
        Alert::Bell
    }
}

fn no_color() -> bool {
    static NO_COLOR: OnceLock<bool> = OnceLock::new();
    *NO_COLOR.get_or_init(|| std::env::var("NO_COLOR").is_ok_and(|v| !v.is_empty()))
}

fn truecolor() -> bool {
    std::env::var("COLORTERM").is_ok_and(|v| {
        let v = v.to_ascii_lowercase();
        v.contains("truecolor") || v.contains("24bit")
    })
}

fn indexed_color(cache: &mut Option<((u8, u8, u8), Color)>, r: u8, g: u8, b: u8) -> Color {
    if let Some((prev, idx)) = *cache
        && prev == (r, g, b)
    {
        return idx;
    }
    let idx = Color::Indexed(ansi256(r, g, b));
    *cache = Some(((r, g, b), idx));
    idx
}

const fn ansi256(r: u8, g: u8, b: u8) -> u8 {
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    const fn level(v: u8) -> u8 {
        if v < 48 {
            0
        } else if v < 115 {
            1
        } else {
            (v - 35) / 40
        }
    }
    const fn dist(a: (u8, u8, u8), b: (u8, u8, u8)) -> u32 {
        let (dr, dg, db) = (
            a.0.abs_diff(b.0) as u32,
            a.1.abs_diff(b.1) as u32,
            a.2.abs_diff(b.2) as u32,
        );
        dr * dr + dg * dg + db * db
    }
    let (ri, gi, bi) = (level(r), level(g), level(b));
    let cube = (
        LEVELS[ri as usize],
        LEVELS[gi as usize],
        LEVELS[bi as usize],
    );
    let avg = (r as u32 + g as u32 + b as u32) / 3;
    let gray_i = if avg > 238 {
        23
    } else if avg < 8 {
        0
    } else {
        (avg - 8) / 10
    };
    let gl = (8 + gray_i * 10) as u8;
    if dist((r, g, b), (gl, gl, gl)) < dist((r, g, b), cube) {
        232 + gray_i as u8
    } else {
        16 + 36 * ri + 6 * gi + bi
    }
}

const fn modes(o: TerminalOptions) -> u8 {
    (if o.alternate_screen { ALTERNATE } else { 0 })
        | (if o.mouse_capture { MOUSE } else { 0 })
        | (if o.keyboard_enhancement { KEYBOARD } else { 0 })
}

#[cfg(unix)]
#[derive(Clone, Copy)]
enum Held {
    Session(u8),
    Raw,
    Nothing,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Active,
    Suspended { stops: bool },
}

#[cfg(unix)]
fn pause_stops() -> io::Result<bool> {
    nanocode_sys::unix::signal::unlisten(nanocode_sys::libc::SIGTSTP)
}

#[cfg(windows)]
const fn pause_stops() -> io::Result<bool> {
    Ok(false)
}

#[cfg(unix)]
fn resume_stops() -> io::Result<()> {
    nanocode_sys::unix::signal::listen(nanocode_sys::libc::SIGTSTP)
}

#[cfg(windows)]
const fn resume_stops() -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
pub(crate) fn stop() -> io::Result<()> {
    let held = release()?;
    let stopped = pause_stops().and_then(|paused| {
        let raised = nanocode_sys::unix::signal::raise(nanocode_sys::libc::SIGTSTP);
        if paused {
            resume_stops()?;
        }
        raised
    });
    reacquire(held)?;
    stopped
}

#[cfg(unix)]
pub(crate) fn refresh() -> io::Result<()> {
    reacquire(release()?)
}

#[cfg(unix)]
fn release() -> io::Result<Held> {
    if ACTIVE.load(Ordering::Acquire) {
        let modes = MODES.load(Ordering::Acquire);
        restore(&mut stdout());
        return Ok(Held::Session(modes));
    }
    if raw_mode_enabled() {
        disable_raw_mode()?;
        return Ok(Held::Raw);
    }
    Ok(Held::Nothing)
}

#[cfg(unix)]
fn reacquire(held: Held) -> io::Result<()> {
    if let Held::Nothing = held {
        return Ok(());
    }
    enable_raw_mode()?;
    if let Held::Session(modes) = held {
        activate(&mut stdout(), modes)?;
        REPAINT.store(true, Ordering::Release);
    }
    Ok(())
}

fn activate(output: &mut impl Write, modes: u8) -> io::Result<()> {
    ACTIVE.store(true, Ordering::Release);
    let mut bytes = Vec::new();
    if modes & ALTERNATE != 0 {
        bytes.extend_from_slice(ansi::ENTER_ALTERNATE_SCREEN.as_bytes());
    }
    for seq in [
        ansi::ENABLE_BRACKETED_PASTE,
        ansi::ENABLE_FOCUS_REPORTING,
        ansi::PUSH_WINDOW_TITLE,
        ansi::HIDE_CURSOR,
    ] {
        bytes.extend_from_slice(seq.as_bytes());
    }
    #[cfg(unix)]
    for seq in [
        ansi::ENABLE_COLOR_SCHEME_UPDATES,
        ansi::QUERY_BACKGROUND_COLOR,
        ansi::QUERY_COLOR_SCHEME,
        ansi::QUERY_PROGRAM_STATUS,
    ] {
        bytes.extend_from_slice(seq.as_bytes());
    }
    if modes & MOUSE != 0 {
        bytes.extend_from_slice(ansi::ENABLE_MOUSE_CAPTURE.as_bytes());
    }
    if modes & KEYBOARD != 0 {
        bytes.extend_from_slice(ansi::PUSH_DISAMBIGUATE_ESCAPE_CODES.as_bytes());
    }
    execute(output, &bytes)?;
    MODES.store(modes, Ordering::Release);
    Ok(())
}

fn restore(output: &mut impl Write) {
    ACTIVE.store(false, Ordering::Release);
    let modes = MODES.swap(0, Ordering::AcqRel);
    drop(disable_raw_mode());
    let mut bytes = Vec::new();
    if modes & KEYBOARD != 0 {
        bytes.extend_from_slice(ansi::POP_KEYBOARD_ENHANCEMENT_FLAGS.as_bytes());
    }
    if modes & MOUSE != 0 {
        bytes.extend_from_slice(ansi::DISABLE_MOUSE_CAPTURE.as_bytes());
    }
    #[cfg(unix)]
    bytes.extend_from_slice(ansi::DISABLE_COLOR_SCHEME_UPDATES.as_bytes());
    if PROGRAM_STATUS.load(Ordering::Acquire) {
        bytes.extend_from_slice(ansi::CLEAR_PROGRAM_STATUS.as_bytes());
    }
    for seq in [
        ansi::END_SYNCHRONIZED_UPDATE,
        ansi::DISABLE_BRACKETED_PASTE,
        ansi::DISABLE_FOCUS_REPORTING,
        ansi::POP_WINDOW_TITLE,
    ] {
        bytes.extend_from_slice(seq.as_bytes());
    }
    if modes & ALTERNATE != 0 {
        bytes.extend_from_slice(ansi::LEAVE_ALTERNATE_SCREEN.as_bytes());
    }
    if CURSOR_STYLED.swap(false, Ordering::AcqRel) {
        bytes.extend_from_slice(ansi::CURSOR_DEFAULT.as_bytes());
    }
    bytes.extend_from_slice(ansi::SHOW_CURSOR.as_bytes());
    drop(execute(output, &bytes));
}

fn install_panic_hook() {
    PANIC_HOOK.call_once(|| {
        let previous = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            if ACTIVE.load(Ordering::Acquire) {
                restore(&mut stdout());
            }
            previous(info);
        }));
    });
}
