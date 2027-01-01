use std::io::Write;

use crate::ui::{
    buffer::{Buffer, Cell},
    style::{Color, Modifier},
};

pub(crate) fn move_to(bytes: &mut Vec<u8>, x: u16, y: u16) {
    let _ = write!(bytes, "\x1b[{};{}H", u32::from(y) + 1, u32::from(x) + 1);
}

fn attribute(bytes: &mut Vec<u8>, code: u8) {
    let _ = write!(bytes, "\x1b[{code}m");
}

fn color(bytes: &mut Vec<u8>, layer: u8, color: Color) {
    let index = match color {
        Color::Reset => {
            let _ = write!(bytes, "{layer}9");
            return;
        }
        Color::Rgb(r, g, b) => {
            let _ = write!(bytes, "{layer}8;2;{r};{g};{b}");
            return;
        }
        Color::Indexed(index) => index,
        Color::Black => 0,
        Color::Red => 1,
        Color::Green => 2,
        Color::Yellow => 3,
        Color::Blue => 4,
        Color::Magenta => 5,
        Color::Cyan => 6,
        Color::Gray => 7,
        Color::DarkGray => 8,
        Color::LightRed => 9,
        Color::LightGreen => 10,
        Color::LightYellow => 11,
        Color::LightBlue => 12,
        Color::LightMagenta => 13,
        Color::LightCyan => 14,
        Color::White => 15,
    };
    let _ = write!(bytes, "{layer}8;5;{index}");
}

fn colors(bytes: &mut Vec<u8>, fg: Option<Color>, bg: Option<Color>, mono: bool) {
    bytes.extend_from_slice(b"\x1b[");
    if !mono && let Some(fg) = fg {
        color(bytes, 3, fg);
    }
    if fg.is_some() && bg.is_some() {
        bytes.push(b';');
    }
    if !mono && let Some(bg) = bg {
        color(bytes, 4, bg);
    }
    bytes.push(b'm');
}

fn modifiers(bytes: &mut Vec<u8>, from: Modifier, to: Modifier) {
    let removed = from - to;
    if removed.contains(Modifier::REVERSED) {
        attribute(bytes, 27);
    }
    let reset_intensity = removed.contains(Modifier::BOLD) || removed.contains(Modifier::DIM);
    if reset_intensity {
        attribute(bytes, 22);
        if to.contains(Modifier::DIM) {
            attribute(bytes, 2);
        }
        if to.contains(Modifier::BOLD) {
            attribute(bytes, 1);
        }
    }
    for (flag, code) in [
        (Modifier::ITALIC, 23),
        (Modifier::UNDERLINED, 24),
        (Modifier::CROSSED_OUT, 29),
        (Modifier::HIDDEN, 28),
    ] {
        if removed.contains(flag) {
            attribute(bytes, code);
        }
    }
    if removed.contains(Modifier::SLOW_BLINK) || removed.contains(Modifier::RAPID_BLINK) {
        attribute(bytes, 25);
    }
    let added = to - from;
    for (flag, code) in [
        (Modifier::REVERSED, 7),
        (Modifier::BOLD, 1),
        (Modifier::ITALIC, 3),
        (Modifier::UNDERLINED, 4),
        (Modifier::DIM, 2),
        (Modifier::CROSSED_OUT, 9),
        (Modifier::HIDDEN, 8),
        (Modifier::SLOW_BLINK, 5),
        (Modifier::RAPID_BLINK, 6),
    ] {
        if added.contains(flag)
            && !(reset_intensity && matches!(flag, Modifier::BOLD | Modifier::DIM))
        {
            attribute(bytes, code);
        }
    }
}

pub(crate) fn draw<'a>(
    bytes: &mut Vec<u8>,
    screen: &Buffer,
    cells: impl Iterator<Item = (u16, u16, &'a Cell)>,
    monochrome: bool,
) -> bool {
    let (mut fg, mut bg, mut modifier) = (Color::Reset, Color::Reset, Modifier::empty());
    let mut last: Option<(u16, u16, bool)> = None;
    let mut rows = None;
    for (x, y, cell) in cells {
        rows = Some(rows.map_or((y, false), |(row, many)| (row, many || row != y)));
        match last {
            Some((col, row, _)) if row == y && col.checked_add(1) == Some(x) => {}
            Some((col, row, true)) if row == y && col < x => {
                let gap = screen.index_of(col + 1, y)..screen.index_of(x, y);
                advance(bytes, &screen.content[gap], x, y, (fg, bg, modifier));
            }
            _ => move_to(bytes, x, y),
        }
        last = Some((x, y, cell.cell_width() == 1));
        if cell.modifier != modifier {
            modifiers(bytes, modifier, cell.modifier);
            modifier = cell.modifier;
        }
        if cell.fg != fg || cell.bg != bg {
            colors(
                bytes,
                (cell.fg != fg).then_some(cell.fg),
                (cell.bg != bg).then_some(cell.bg),
                monochrome,
            );
            (fg, bg) = (cell.fg, cell.bg);
        }
        bytes.extend_from_slice(cell.symbol_bytes());
    }
    if fg != Color::Reset || bg != Color::Reset || !modifier.is_empty() {
        attribute(bytes, 0);
    }
    rows.is_some_and(|(_, many)| many)
}

fn advance(bytes: &mut Vec<u8>, gap: &[Cell], x: u16, y: u16, style: (Color, Color, Modifier)) {
    let forward = gap.len();
    let jump = 4 + digits(u32::from(y) + 1) + digits(u32::from(x) + 1);
    let step = 3 + digits(forward as u32);
    let fill = gap.iter().try_fold(0, |len, cell| {
        (cell.cell_width() == 1 && (cell.fg, cell.bg, cell.modifier) == style)
            .then(|| len + cell.symbol_bytes().len())
    });
    match fill {
        Some(len) if len <= jump.min(step) => {
            for cell in gap {
                bytes.extend_from_slice(cell.symbol_bytes());
            }
        }
        _ if step < jump => {
            let _ = write!(bytes, "\x1b[{forward}C");
        }
        _ => move_to(bytes, x, y),
    }
}

const fn digits(value: u32) -> usize {
    match value.checked_ilog10() {
        Some(log) => log as usize + 1,
        None => 1,
    }
}

pub(crate) fn scroll(bytes: &mut Vec<u8>, top: u16, bottom: u16, lines: u16, up: bool) {
    let _ = write!(bytes, "\x1b[{};{}r", u32::from(top) + 1, bottom);
    move_to(bytes, 0, top);
    let op = if up { 'M' } else { 'L' };
    let _ = write!(bytes, "\x1b[{lines}{op}\x1b[r");
}

pub const BEGIN_SYNCHRONIZED_UPDATE: &str = "\x1b[?2026h";
pub const END_SYNCHRONIZED_UPDATE: &str = "\x1b[?2026l";
pub const ENTER_ALTERNATE_SCREEN: &str = "\x1b[?1049h";
pub const LEAVE_ALTERNATE_SCREEN: &str = "\x1b[?1049l";
pub const ENABLE_BRACKETED_PASTE: &str = "\x1b[?2004h";
pub const DISABLE_BRACKETED_PASTE: &str = "\x1b[?2004l";
pub const ENABLE_FOCUS_REPORTING: &str = "\x1b[?1004h";
pub const DISABLE_FOCUS_REPORTING: &str = "\x1b[?1004l";
pub const PUSH_WINDOW_TITLE: &str = "\x1b[22;2t";
pub const POP_WINDOW_TITLE: &str = "\x1b[23;2t";
pub const ENABLE_MOUSE_CAPTURE: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1015h\x1b[?1006h";
pub const DISABLE_MOUSE_CAPTURE: &str = "\x1b[?1006l\x1b[?1015l\x1b[?1003l\x1b[?1002l\x1b[?1000l";
pub const PUSH_DISAMBIGUATE_ESCAPE_CODES: &str = "\x1b[>1u";
pub const POP_KEYBOARD_ENHANCEMENT_FLAGS: &str = "\x1b[<1u";
pub const ENABLE_COLOR_SCHEME_UPDATES: &str = "\x1b[?2031h";
pub const DISABLE_COLOR_SCHEME_UPDATES: &str = "\x1b[?2031l";
pub const QUERY_BACKGROUND_COLOR: &str = "\x1b]11;?\x1b\\";
pub const QUERY_COLOR_SCHEME: &str = "\x1b[?996n";
pub const QUERY_PROGRAM_STATUS: &str = "\x1b]7501;?\x1b\\";
pub const CLEAR_PROGRAM_STATUS: &str = "\x1b]7501;state=clear\x1b\\";
pub const HIDE_CURSOR: &str = "\x1b[?25l";
pub const SHOW_CURSOR: &str = "\x1b[?25h";
pub const CURSOR_DEFAULT: &str = "\x1b[0 q";
pub const CURSOR_BLOCK: &str = "\x1b[2 q";
pub const CURSOR_UNDERLINE: &str = "\x1b[4 q";
pub const CURSOR_BAR: &str = "\x1b[6 q";
pub const CLEAR_LINE: &str = "\x1b[2K";
pub const CLEAR_BELOW: &str = "\x1b[J";
pub const RESET_ATTRIBUTES: &str = "\x1b[0m";

pub(crate) const fn cursor_style(style: super::CursorStyle) -> &'static str {
    match style {
        super::CursorStyle::Default => CURSOR_DEFAULT,
        super::CursorStyle::Block => CURSOR_BLOCK,
        super::CursorStyle::Underline => CURSOR_UNDERLINE,
        super::CursorStyle::Bar => CURSOR_BAR,
    }
}

const PROGRAM_STATUS_TITLE_BYTES: usize = 192;
const PROGRAM_STATUS_MESSAGE_BYTES: usize = 2048;
const PROGRAM_STATUS_SEQUENCE_BYTES: usize = 4096;
pub(crate) const PROGRAM_STATUS_MAX_RECORDS: usize = 256;

fn status_segment(segment: &str) -> bool {
    (1..=32).contains(&segment.len())
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.+-".contains(&b))
}

pub(crate) fn reportable_status_child(id: &str, report: &super::ProgramStatusRecord) -> bool {
    if id.len() > 128 || id.split('/').count() > 8 || !id.split('/').all(status_segment) {
        nanocode_trace::warn!(target: "nanocode", %id, "invalid OSC 7501 record ID");
        return false;
    }
    reportable_status_text("title", &report.title, PROGRAM_STATUS_TITLE_BYTES)
        && reportable_status_text("msg", &report.message, PROGRAM_STATUS_MESSAGE_BYTES)
}

fn reportable_status_text(key: &str, value: &str, limit: usize) -> bool {
    if value.len() <= limit {
        return true;
    }
    nanocode_trace::warn!(
        target: "nanocode", field = key, bytes = value.len(), limit,
        "OSC 7501 text limit exceeded"
    );
    false
}

pub(super) enum StatusAddress<'a> {
    Root(&'a str),
    Child(&'a str),
}

pub(super) fn program_status(
    bytes: &mut Vec<u8>,
    address: StatusAddress<'_>,
    report: &super::ProgramStatusRecord,
) {
    use super::{Blocker, ProgramStatus};
    let state = match report.status {
        ProgramStatus::Idle => "idle",
        ProgramStatus::Working => "working",
        ProgramStatus::Done => "done",
        ProgramStatus::Blocked(Blocker::Auth) => "blocked:kind=auth",
        ProgramStatus::Blocked(Blocker::Hand) => "blocked",
        ProgramStatus::Error => "error",
    };
    let start = bytes.len();
    let _ = write!(bytes, "\x1b]7501;state={state}");
    match address {
        StatusAddress::Root(app) => {
            assert!(status_segment(app), "invalid program status app");
            let _ = write!(bytes, ":app={app}");
        }
        StatusAddress::Child(id) => {
            let _ = write!(bytes, ":id={id}");
        }
    }
    for (key, value, limit) in [
        ("title", &report.title, PROGRAM_STATUS_TITLE_BYTES),
        ("msg", &report.message, PROGRAM_STATUS_MESSAGE_BYTES),
    ] {
        if !value.is_empty() && reportable_status_text(key, value, limit) {
            let mut encoded = format!(":{key}=");
            nanocode_sys::base64::STANDARD.encode_string(value, &mut encoded);
            bytes.extend_from_slice(encoded.as_bytes());
        }
    }
    bytes.extend_from_slice(b"\x1b\\");
    debug_assert!(bytes.len() - start <= PROGRAM_STATUS_SEQUENCE_BYTES);
}

pub(crate) fn clear_status_child(bytes: &mut Vec<u8>, id: &str) {
    let start = bytes.len();
    let _ = write!(bytes, "\x1b]7501;state=clear:id={id}\x1b\\");
    debug_assert!(bytes.len() - start <= PROGRAM_STATUS_SEQUENCE_BYTES);
}

pub(super) fn reportable_title(title: Option<&str>) -> Option<&str> {
    title.filter(|t| {
        !t.is_empty() && t.len() <= PROGRAM_STATUS_TITLE_BYTES && !t.chars().any(char::is_control)
    })
}

pub(crate) fn notification(
    bytes: &mut Vec<u8>,
    alert: super::Alert,
    app: &str,
    status: super::ProgramStatus,
    title: Option<&str>,
) {
    use super::{Alert, Blocker, ProgramStatus};
    let state = match status {
        ProgramStatus::Idle | ProgramStatus::Working => return,
        ProgramStatus::Done => "Finished",
        ProgramStatus::Error => "Failed",
        ProgramStatus::Blocked(Blocker::Auth) => "Needs sign-in",
        ProgramStatus::Blocked(Blocker::Hand) => "Waiting for a hand to connect",
    };
    let body = match reportable_title(title) {
        Some(title) => format!("{state}: {title}"),
        None => state.to_owned(),
    };
    let _ = match alert {
        Alert::Osc9 => write!(bytes, "\x1b]9;{app}: {body}\x07"),
        Alert::Osc777 => write!(bytes, "\x1b]777;notify;{app};{body}\x07"),
        Alert::Bell => write!(bytes, "\x07"),
    };
}

pub(crate) fn program_resume(
    bytes: &mut Vec<u8>,
    token: &str,
    pid: u32,
    time: u64,
    resume: super::ProgramResume<'_>,
) {
    let reportable = |text: &str| !text.chars().any(char::is_control);
    let command = match resume {
        super::ProgramResume::Command { argv, cwd }
            if argv.len() <= 64
                && argv
                    .first()
                    .is_some_and(|p| !p.is_empty() && !p.starts_with('-'))
                && argv.iter().all(|a| reportable(a))
                && cwd.starts_with('/')
                && reportable(cwd) =>
        {
            let mut command = String::from(":argv=");
            for (index, arg) in argv.iter().enumerate() {
                if index > 0 {
                    command.push(',');
                }
                nanocode_sys::base64::STANDARD.encode_string(arg, &mut command);
            }
            command.push_str(":cwd=");
            nanocode_sys::base64::STANDARD.encode_string(cwd, &mut command);
            Some(command)
        }
        _ => None,
    };
    let start = bytes.len();
    if let Some(command) = &command {
        resume_report(bytes, token, pid, time, command);
        if bytes.len() - start <= 2048 {
            return;
        }
        bytes.truncate(start);
    }
    resume_report(bytes, token, pid, time, ":clear=1");
}

fn resume_report(bytes: &mut Vec<u8>, token: &str, pid: u32, time: u64, keys: &str) {
    let body = format!("pid={pid}:time={time}{keys}");
    let mut hash = nanocode_digest::Sha256::new();
    hash.update(body.as_bytes());
    hash.update(b":");
    hash.update(token.as_bytes());
    let _ = write!(bytes, "\x1b]7577;{body}:mac=");
    for byte in hash.finalize() {
        let _ = write!(bytes, "{byte:02x}");
    }
    bytes.extend_from_slice(b"\x1b\\");
}

pub(crate) fn copy_to_clipboard(bytes: &mut Vec<u8>, text: &str) {
    let mut encoded = String::from("\x1b]52;c;");
    nanocode_sys::base64::STANDARD.encode_string(text, &mut encoded);
    encoded.push_str("\x1b\\");
    bytes.extend_from_slice(encoded.as_bytes());
}
