use crate::theme::ColorScheme;

use super::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MediaKeyCode,
    ModifierKeyCode, MouseButton, MouseEvent, MouseEventKind,
};

#[derive(Debug)]
pub(crate) struct Invalid;

pub(crate) enum Parsed {
    Event(Event),
    Reply,
}

type Outcome = Result<Option<Parsed>, Invalid>;

const ESCAPE: u8 = 0x1b;
const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

fn key(code: KeyCode) -> Outcome {
    Ok(Some(Parsed::Event(Event::Key(KeyEvent::from(code)))))
}

const fn control(ch: char) -> Outcome {
    Ok(Some(Parsed::Event(Event::Key(KeyEvent::new(
        KeyCode::Char(ch),
        KeyModifiers::CONTROL,
    )))))
}

const fn cursor_or_fn(byte: u8) -> Option<KeyCode> {
    Some(match byte {
        b'A' => KeyCode::Up,
        b'B' => KeyCode::Down,
        b'C' => KeyCode::Right,
        b'D' => KeyCode::Left,
        b'F' => KeyCode::End,
        b'H' => KeyCode::Home,
        b'P' => KeyCode::F(1),
        b'Q' => KeyCode::F(2),
        b'R' => KeyCode::F(3),
        b'S' => KeyCode::F(4),
        _ => return None,
    })
}

pub(crate) fn parse_event(buffer: &[u8], more: bool) -> Outcome {
    let Some(&first) = buffer.first() else {
        return Ok(None);
    };
    match first {
        ESCAPE => match buffer.get(1) {
            None if more => Ok(None),
            None => key(KeyCode::Esc),
            Some(b'O') => match buffer.get(2) {
                None => Ok(None),
                Some(&b) => cursor_or_fn(b).map_or(Err(Invalid), key),
            },
            Some(b'[') => parse_csi(buffer),
            Some(b']') if buffer.len() > 2 || more => parse_osc(buffer),
            Some(&ESCAPE) => key(KeyCode::Esc),
            Some(_) => parse_event(&buffer[1..], more).map(|parsed| {
                parsed.map(|parsed| match parsed {
                    Parsed::Event(Event::Key(mut event)) => {
                        event.modifiers |= KeyModifiers::ALT;
                        Parsed::Event(Event::Key(event))
                    }
                    other => other,
                })
            }),
        },
        b'\r' => key(KeyCode::Enter),
        b'\n' if !crate::terminal::raw_mode_enabled() => key(KeyCode::Enter),
        b'\t' => key(KeyCode::Tab),
        0x7f => key(KeyCode::Backspace),
        v @ 0x01..=0x1a => control(char::from(v - 0x01 + b'a')),
        v @ 0x1c..=0x1f => control(char::from(v - 0x1c + b'4')),
        0 => control(' '),
        _ => parse_utf8_char(buffer).map(|ch| {
            ch.map(|ch| {
                let mods = if ch.is_uppercase() {
                    KeyModifiers::SHIFT
                } else {
                    KeyModifiers::empty()
                };
                Parsed::Event(Event::Key(KeyEvent::new(KeyCode::Char(ch), mods)))
            })
        }),
    }
}

fn parse_csi(buffer: &[u8]) -> Outcome {
    assert!(buffer.starts_with(b"\x1b["));
    let Some(&third) = buffer.get(2) else {
        return Ok(None);
    };
    let last = buffer[buffer.len() - 1];
    let event = match third {
        b'[' => match buffer.get(3) {
            None => None,
            Some(&v @ b'A'..=b'E') => Some(Event::Key(KeyCode::F(1 + v - b'A').into())),
            Some(_) => return Err(Invalid),
        },
        b'Z' => Some(Event::Key(KeyEvent::new(
            KeyCode::BackTab,
            KeyModifiers::SHIFT,
        ))),
        b'M' => return parse_normal_mouse(buffer),
        b'<' => return parse_sgr_mouse(buffer),
        b'I' => Some(Event::FocusGained),
        b'O' => Some(Event::FocusLost),
        b';' => return parse_modifier_key_code(buffer),
        b'?' => match last {
            b'u' if buffer.len() < 5 => return Ok(None),
            b'u' | b'c' => return Ok(Some(Parsed::Reply)),
            b'n' => return parse_color_scheme_report(buffer),
            _ => None,
        },
        b'0'..=b'9' => {
            if buffer.len() == 3 || !(64..=126).contains(&last) {
                None
            } else if buffer.starts_with(PASTE_START) {
                return parse_paste(buffer);
            } else {
                return match last {
                    b'M' => parse_rxvt_mouse(buffer),
                    b'~' => parse_special_key_code(buffer),
                    b'u' => parse_u_encoded_key_code(buffer),
                    b'R' => parse_cursor_position(buffer),
                    _ => parse_modifier_key_code(buffer),
                };
            }
        }
        b if b != b'R' && cursor_or_fn(b).is_some() => {
            Some(Event::Key(cursor_or_fn(b).expect("checked").into()))
        }
        _ => return Err(Invalid),
    };
    Ok(event.map(Parsed::Event))
}

fn parse_osc(buffer: &[u8]) -> Outcome {
    let body = if let Some(body) = buffer.strip_suffix(b"\x07") {
        body
    } else if let Some(body) = buffer.strip_suffix(b"\x1b\\") {
        body
    } else if buffer[2..]
        .iter()
        .enumerate()
        .any(|(i, b)| b.is_ascii_control() && !(*b == ESCAPE && i + 3 == buffer.len()))
    {
        return Err(Invalid);
    } else {
        return Ok(None);
    };
    if body[2..].starts_with(b"7501;?") {
        crate::terminal::PROGRAM_STATUS.store(true, std::sync::atomic::Ordering::Release);
        return Ok(Some(Parsed::Reply));
    }
    match body[2..].strip_prefix(b"11;") {
        Some(color) => {
            parse_background(color).map(|scheme| Some(Parsed::Event(Event::ColorScheme(scheme))))
        }
        None => Ok(Some(Parsed::Reply)),
    }
}

fn parse_background(color: &[u8]) -> Result<ColorScheme, Invalid> {
    let channels = std::str::from_utf8(color)
        .map_err(|_| Invalid)?
        .strip_prefix("rgb:")
        .ok_or(Invalid)?;
    let (mut luminance, mut count) = (0.0, 0);
    for (channel, weight) in channels.split('/').zip([0.2126, 0.7152, 0.0722]) {
        let digits = u32::try_from(channel.len()).map_err(|_| Invalid)?;
        if !(1..=4).contains(&digits) {
            return Err(Invalid);
        }
        let value = u32::from_str_radix(channel, 16).map_err(|_| Invalid)?;
        luminance += weight * f64::from(value) / f64::from(16_u32.pow(digits) - 1);
        count += 1;
    }
    if count != 3 {
        return Err(Invalid);
    }
    Ok(if luminance > 0.5 {
        ColorScheme::Light
    } else {
        ColorScheme::Dark
    })
}

fn parse_color_scheme_report(buffer: &[u8]) -> Outcome {
    let scheme = match parameters(buffer, 3)? {
        "997;1" => ColorScheme::Dark,
        "997;2" => ColorScheme::Light,
        _ => return Ok(Some(Parsed::Reply)),
    };
    Ok(Some(Parsed::Event(Event::ColorScheme(scheme))))
}

fn parameters(buffer: &[u8], start: usize) -> Result<&str, Invalid> {
    std::str::from_utf8(&buffer[start..buffer.len() - 1]).map_err(|_| Invalid)
}

fn next_parsed<T: std::str::FromStr>(fields: &mut dyn Iterator<Item = &str>) -> Result<T, Invalid> {
    fields.next().ok_or(Invalid)?.parse().map_err(|_| Invalid)
}

fn coordinate(fields: &mut dyn Iterator<Item = &str>) -> Result<u16, Invalid> {
    Ok(next_parsed::<u16>(fields)?.wrapping_sub(1))
}

fn modifier_and_kind(fields: &mut dyn Iterator<Item = &str>) -> Result<(u8, u8), Invalid> {
    let mut parts = fields.next().ok_or(Invalid)?.split(':');
    Ok((
        next_parsed::<u8>(&mut parts)?,
        next_parsed::<u8>(&mut parts).unwrap_or(1),
    ))
}

fn parse_cursor_position(buffer: &[u8]) -> Outcome {
    let mut fields = parameters(buffer, 2)?.split(';');
    next_parsed::<u16>(&mut fields)?;
    next_parsed::<u16>(&mut fields)?;
    Ok(Some(Parsed::Reply))
}

fn modifiers_of(mask: u8) -> KeyModifiers {
    let m = mask.saturating_sub(1);
    let mut out = KeyModifiers::empty();
    for (bit, flag) in [
        (1, KeyModifiers::SHIFT),
        (2, KeyModifiers::ALT),
        (4, KeyModifiers::CONTROL),
        (8, KeyModifiers::SUPER),
        (16, KeyModifiers::HYPER),
        (32, KeyModifiers::META),
    ] {
        if m & bit != 0 {
            out |= flag;
        }
    }
    out
}

fn state_of(mask: u8) -> KeyEventState {
    let m = mask.saturating_sub(1);
    let mut s = KeyEventState::NONE;
    if m & 64 != 0 {
        s |= KeyEventState::CAPS_LOCK;
    }
    if m & 128 != 0 {
        s |= KeyEventState::NUM_LOCK;
    }
    s
}

const fn kind_of(kind: u8) -> KeyEventKind {
    match kind {
        2 => KeyEventKind::Repeat,
        3 => KeyEventKind::Release,
        _ => KeyEventKind::Press,
    }
}

fn parse_modifier_key_code(buffer: &[u8]) -> Outcome {
    let mut fields = parameters(buffer, 2)?.split(';');
    fields.next();
    let (modifiers, kind) = if let Ok((mask, kind)) = modifier_and_kind(&mut fields) {
        (modifiers_of(mask), kind_of(kind))
    } else if buffer.len() > 3 {
        let d = char::from(buffer[buffer.len() - 2])
            .to_digit(10)
            .ok_or(Invalid)?;
        (modifiers_of(d as u8), KeyEventKind::Press)
    } else {
        (KeyModifiers::NONE, KeyEventKind::Press)
    };
    let code = cursor_or_fn(buffer[buffer.len() - 1]).ok_or(Invalid)?;
    Ok(Some(Parsed::Event(Event::Key(KeyEvent::new_with_kind(
        code, modifiers, kind,
    )))))
}

const KEYPAD_CODES: [KeyCode; 29] = [
    KeyCode::Char('0'),
    KeyCode::Char('1'),
    KeyCode::Char('2'),
    KeyCode::Char('3'),
    KeyCode::Char('4'),
    KeyCode::Char('5'),
    KeyCode::Char('6'),
    KeyCode::Char('7'),
    KeyCode::Char('8'),
    KeyCode::Char('9'),
    KeyCode::Char('.'),
    KeyCode::Char('/'),
    KeyCode::Char('*'),
    KeyCode::Char('-'),
    KeyCode::Char('+'),
    KeyCode::Enter,
    KeyCode::Char('='),
    KeyCode::Char(','),
    KeyCode::Left,
    KeyCode::Right,
    KeyCode::Up,
    KeyCode::Down,
    KeyCode::PageUp,
    KeyCode::PageDown,
    KeyCode::Home,
    KeyCode::End,
    KeyCode::Insert,
    KeyCode::Delete,
    KeyCode::KeypadBegin,
];

const MEDIA_CODES: [MediaKeyCode; 13] = [
    MediaKeyCode::Play,
    MediaKeyCode::Pause,
    MediaKeyCode::PlayPause,
    MediaKeyCode::Reverse,
    MediaKeyCode::Stop,
    MediaKeyCode::FastForward,
    MediaKeyCode::Rewind,
    MediaKeyCode::TrackNext,
    MediaKeyCode::TrackPrevious,
    MediaKeyCode::Record,
    MediaKeyCode::LowerVolume,
    MediaKeyCode::RaiseVolume,
    MediaKeyCode::MuteVolume,
];

const MODIFIER_CODES: [ModifierKeyCode; 14] = [
    ModifierKeyCode::LeftShift,
    ModifierKeyCode::LeftControl,
    ModifierKeyCode::LeftAlt,
    ModifierKeyCode::LeftSuper,
    ModifierKeyCode::LeftHyper,
    ModifierKeyCode::LeftMeta,
    ModifierKeyCode::RightShift,
    ModifierKeyCode::RightControl,
    ModifierKeyCode::RightAlt,
    ModifierKeyCode::RightSuper,
    ModifierKeyCode::RightHyper,
    ModifierKeyCode::RightMeta,
    ModifierKeyCode::IsoLevel3Shift,
    ModifierKeyCode::IsoLevel5Shift,
];

fn functional_key_code(cp: u32) -> Option<(KeyCode, KeyEventState)> {
    if (57399..=57427).contains(&cp) {
        return Some((KEYPAD_CODES[(cp - 57399) as usize], KeyEventState::KEYPAD));
    }
    let code = match cp {
        57358 => KeyCode::CapsLock,
        57359 => KeyCode::ScrollLock,
        57360 => KeyCode::NumLock,
        57361 => KeyCode::PrintScreen,
        57362 => KeyCode::Pause,
        57363 => KeyCode::Menu,
        57376..=57398 => KeyCode::F((cp - 57376 + 13) as u8),
        57428..=57440 => KeyCode::Media(MEDIA_CODES[(cp - 57428) as usize]),
        57441..=57454 => KeyCode::Modifier(MODIFIER_CODES[(cp - 57441) as usize]),
        _ => return None,
    };
    Some((code, KeyEventState::NONE))
}

fn parse_u_encoded_key_code(buffer: &[u8]) -> Outcome {
    let mut fields = parameters(buffer, 2)?.split(';');
    let mut codepoints = fields.next().ok_or(Invalid)?.split(':');
    let cp = next_parsed::<u32>(&mut codepoints)?;
    let (mut modifiers, kind, mod_state) = match modifier_and_kind(&mut fields) {
        Ok((mask, kind)) => (modifiers_of(mask), kind_of(kind), state_of(mask)),
        Err(Invalid) => (KeyModifiers::NONE, KeyEventKind::Press, KeyEventState::NONE),
    };
    let (mut code, code_state) = if let Some(found) = functional_key_code(cp) {
        found
    } else if let Some(ch) = char::from_u32(cp) {
        let code = match ch {
            '\x1b' => KeyCode::Esc,
            '\r' => KeyCode::Enter,
            '\n' if !crate::terminal::raw_mode_enabled() => KeyCode::Enter,
            '\t' if modifiers.contains(KeyModifiers::SHIFT) => KeyCode::BackTab,
            '\t' => KeyCode::Tab,
            '\x7f' => KeyCode::Backspace,
            _ => KeyCode::Char(ch),
        };
        (code, KeyEventState::NONE)
    } else {
        return Err(Invalid);
    };
    if let KeyCode::Modifier(modifier) = code {
        modifiers |= match modifier {
            ModifierKeyCode::LeftAlt | ModifierKeyCode::RightAlt => KeyModifiers::ALT,
            ModifierKeyCode::LeftControl | ModifierKeyCode::RightControl => KeyModifiers::CONTROL,
            ModifierKeyCode::LeftShift | ModifierKeyCode::RightShift => KeyModifiers::SHIFT,
            ModifierKeyCode::LeftSuper | ModifierKeyCode::RightSuper => KeyModifiers::SUPER,
            ModifierKeyCode::LeftHyper | ModifierKeyCode::RightHyper => KeyModifiers::HYPER,
            ModifierKeyCode::LeftMeta | ModifierKeyCode::RightMeta => KeyModifiers::META,
            ModifierKeyCode::IsoLevel3Shift | ModifierKeyCode::IsoLevel5Shift => KeyModifiers::NONE,
        };
    }
    if modifiers.contains(KeyModifiers::SHIFT)
        && let Some(shifted) = codepoints
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .and_then(char::from_u32)
    {
        code = KeyCode::Char(shifted);
        modifiers.remove(KeyModifiers::SHIFT);
    }
    Ok(Some(Parsed::Event(Event::Key(
        KeyEvent::new_with_kind_and_state(code, modifiers, kind, code_state | mod_state),
    ))))
}

fn parse_special_key_code(buffer: &[u8]) -> Outcome {
    let mut fields = parameters(buffer, 2)?.split(';');
    let first = next_parsed::<u8>(&mut fields)?;
    let (modifiers, kind, state) = match modifier_and_kind(&mut fields) {
        Ok((mask, kind)) => (modifiers_of(mask), kind_of(kind), state_of(mask)),
        Err(Invalid) => (KeyModifiers::NONE, KeyEventKind::Press, KeyEventState::NONE),
    };
    let code = match first {
        1 | 7 => KeyCode::Home,
        2 => KeyCode::Insert,
        3 => KeyCode::Delete,
        4 | 8 => KeyCode::End,
        5 => KeyCode::PageUp,
        6 => KeyCode::PageDown,
        v @ 11..=15 => KeyCode::F(v - 10),
        v @ 17..=21 => KeyCode::F(v - 11),
        v @ 23..=26 => KeyCode::F(v - 12),
        v @ 28..=29 => KeyCode::F(v - 15),
        v @ 31..=34 => KeyCode::F(v - 17),
        _ => return Err(Invalid),
    };
    Ok(Some(Parsed::Event(Event::Key(
        KeyEvent::new_with_kind_and_state(code, modifiers, kind, state),
    ))))
}

const fn mouse(kind: MouseEventKind, column: u16, row: u16, modifiers: KeyModifiers) -> Outcome {
    Ok(Some(Parsed::Event(Event::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers,
    }))))
}

fn parse_rxvt_mouse(buffer: &[u8]) -> Outcome {
    let mut fields = parameters(buffer, 2)?.split(';');
    let button = next_parsed::<u8>(&mut fields)?
        .checked_sub(32)
        .ok_or(Invalid)?;
    let (kind, modifiers) = parse_button(button)?;
    mouse(
        kind,
        coordinate(&mut fields)?,
        coordinate(&mut fields)?,
        modifiers,
    )
}

fn parse_normal_mouse(buffer: &[u8]) -> Outcome {
    if buffer.len() < 6 {
        return Ok(None);
    }
    let (kind, modifiers) = parse_button(buffer[3].checked_sub(32).ok_or(Invalid)?)?;
    let pos = |b: u8| u16::from(b.saturating_sub(32)).wrapping_sub(1);
    mouse(kind, pos(buffer[4]), pos(buffer[5]), modifiers)
}

fn parse_sgr_mouse(buffer: &[u8]) -> Outcome {
    if !buffer.ends_with(b"m") && !buffer.ends_with(b"M") {
        return Ok(None);
    }
    let mut fields = parameters(buffer, 3)?.split(';');
    let (mut kind, modifiers) = parse_button(next_parsed::<u8>(&mut fields)?)?;
    let (column, row) = (coordinate(&mut fields)?, coordinate(&mut fields)?);
    if let MouseEventKind::Down(btn) = kind
        && buffer.ends_with(b"m")
    {
        kind = MouseEventKind::Up(btn);
    }
    mouse(kind, column, row, modifiers)
}

fn parse_button(button: u8) -> Result<(MouseEventKind, KeyModifiers), Invalid> {
    let number = (button & 0b0000_0011) | ((button & 0b1100_0000) >> 4);
    let dragging = button & 0b0010_0000 != 0;
    let kind = match (number, dragging) {
        (0, false) => MouseEventKind::Down(MouseButton::Left),
        (1, false) => MouseEventKind::Down(MouseButton::Middle),
        (2, false) => MouseEventKind::Down(MouseButton::Right),
        (0, true) => MouseEventKind::Drag(MouseButton::Left),
        (1, true) => MouseEventKind::Drag(MouseButton::Middle),
        (2, true) => MouseEventKind::Drag(MouseButton::Right),
        (3, false) => MouseEventKind::Up(MouseButton::Left),
        (3..=5, true) => MouseEventKind::Moved,
        (4, false) => MouseEventKind::ScrollUp,
        (5, false) => MouseEventKind::ScrollDown,
        (6, false) => MouseEventKind::ScrollLeft,
        (7, false) => MouseEventKind::ScrollRight,
        _ => return Err(Invalid),
    };
    let mut modifiers = KeyModifiers::empty();
    for (bit, flag) in [
        (0b0000_0100, KeyModifiers::SHIFT),
        (0b0000_1000, KeyModifiers::ALT),
        (0b0001_0000, KeyModifiers::CONTROL),
    ] {
        if button & bit != 0 {
            modifiers |= flag;
        }
    }
    Ok((kind, modifiers))
}

fn parse_paste(buffer: &[u8]) -> Outcome {
    if !buffer.ends_with(PASTE_END) {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&buffer[PASTE_START.len()..buffer.len() - PASTE_END.len()]);
    Ok(Some(Parsed::Event(Event::Paste(text.into_owned()))))
}

fn parse_utf8_char(buffer: &[u8]) -> Result<Option<char>, Invalid> {
    if let Ok(text) = std::str::from_utf8(buffer) {
        return text.chars().next().map(Some).ok_or(Invalid);
    }
    let required = match buffer[0] {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => return Err(Invalid),
    };
    if required > 1 && buffer[1..].iter().any(|b| b & 0xc0 != 0x80) {
        return Err(Invalid);
    }
    if buffer.len() < required {
        Ok(None)
    } else {
        Err(Invalid)
    }
}

#[derive(Default)]
pub(crate) struct Parser {
    buffer: Vec<u8>,
    events: std::collections::VecDeque<Event>,
}

impl Parser {
    pub(crate) fn advance(&mut self, bytes: &[u8], more: bool) {
        for (index, &byte) in bytes.iter().enumerate() {
            self.buffer.push(byte);
            match parse_event(&self.buffer, index + 1 < bytes.len() || more) {
                Ok(Some(parsed)) => {
                    if let Parsed::Event(event) = parsed {
                        self.events.push_back(event);
                    }
                    self.buffer.clear();
                }
                Ok(None) => {}
                Err(Invalid) => self.buffer.clear(),
            }
        }
    }

    pub(crate) fn next_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }
}
