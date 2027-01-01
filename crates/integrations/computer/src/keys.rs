#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Return,
    Tab,
    Space,
    Backspace,
    Escape,
    ForwardDelete,
    Home,
    End,
    PageUp,
    PageDown,
    Left,
    Right,
    Down,
    Up,
    F(u8),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub command: bool,
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
}

impl Modifiers {
    pub(crate) fn apply_name(&mut self, name: &str) -> Result<(), String> {
        let flag = match name.trim().to_ascii_lowercase().as_str() {
            "cmd" | "command" | "meta" | "super" | "win" => &mut self.command,
            "ctrl" | "control" => &mut self.control,
            "alt" | "option" | "opt" => &mut self.alt,
            "shift" => &mut self.shift,
            other => {
                return Err(format!(
                    "{other} is not a modifier; use cmd, ctrl, alt or shift"
                ));
            }
        };
        *flag = true;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chord {
    pub key: Key,
    pub modifiers: Modifiers,
}

impl Chord {
    pub fn parse(spec: &str) -> Result<Self, String> {
        let spec = spec.trim();
        if spec.is_empty() {
            return Err("key is required, such as Return, Escape or cmd+a".into());
        }
        let (mods, last) = match spec.strip_suffix("++") {
            Some(rest) => (rest, "+"),
            None if spec == "+" => ("", "+"),
            None => spec.rsplit_once('+').unwrap_or(("", spec)),
        };
        let mut modifiers = Modifiers::default();
        for part in mods.split('+').filter(|p| !p.is_empty()) {
            modifiers.apply_name(part)?;
        }
        let key =
            Key::named(last).ok_or_else(|| format!("{last} is not a key this engine knows"))?;
        Ok(Self { key, modifiers })
    }
}

impl Key {
    fn named(key: &str) -> Option<Self> {
        let mut chars = key.chars();
        if let (Some(c), None) = (chars.next(), chars.next()) {
            return (c != '\0' && !c.is_control()).then_some(if c == ' ' {
                Self::Space
            } else {
                Self::Char(c)
            });
        }
        let name = key.to_ascii_lowercase().replace(['_', ' ', '-'], "");
        Some(match name.as_str() {
            "return" | "enter" | "kpenter" => Self::Return,
            "tab" => Self::Tab,
            "space" => Self::Space,
            "delete" | "backspace" => Self::Backspace,
            "escape" | "esc" => Self::Escape,
            "forwarddelete" => Self::ForwardDelete,
            "home" => Self::Home,
            "end" => Self::End,
            "pageup" | "prior" => Self::PageUp,
            "pagedown" | "next" => Self::PageDown,
            "left" | "arrowleft" => Self::Left,
            "right" | "arrowright" => Self::Right,
            "down" | "arrowdown" => Self::Down,
            "up" | "arrowup" => Self::Up,
            "minus" => Self::Char('-'),
            "plus" => Self::Char('+'),
            "equal" => Self::Char('='),
            "comma" => Self::Char(','),
            "period" => Self::Char('.'),
            "slash" => Self::Char('/'),
            _ => match name.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()) {
                Some(n @ 1..=12) => Self::F(n),
                _ => return None,
            },
        })
    }
}

#[cfg(target_os = "macos")]
pub mod mac {
    use super::{Chord, Key, Modifiers};

    pub const SHIFT: u64 = 0x2_0000;
    pub const CONTROL: u64 = 0x4_0000;
    pub const OPTION: u64 = 0x8_0000;
    pub const COMMAND: u64 = 0x10_0000;

    const PLAIN: &str = "asdfhgzxcv\0bqweryt123465=97-80]ou[ip\0lj'k;\\,/nm.\0 \u{60}";
    const SHIFTED: &str = "ASDFHGZXCV\0BQWERYT!@#$^%+(&_*)}OU{IP\0LJ\"K:|<?NM>\0\0~";
    const F_CODES: [usize; 12] = [122, 120, 99, 118, 96, 97, 98, 100, 101, 109, 103, 111];

    pub(crate) const fn flags(m: Modifiers) -> u64 {
        (if m.command { COMMAND } else { 0 })
            | (if m.control { CONTROL } else { 0 })
            | (if m.alt { OPTION } else { 0 })
            | (if m.shift { SHIFT } else { 0 })
    }

    pub fn code(chord: &Chord) -> Result<(u16, u64), String> {
        let (code, shift) = match chord.key {
            Key::Char(c) => PLAIN
                .chars()
                .position(|p| p == c)
                .map(|c| (c, false))
                .or_else(|| SHIFTED.chars().position(|p| p == c).map(|c| (c, true)))
                .ok_or_else(|| format!("{c} is not a key this engine knows"))?,
            other => (named(other), false),
        };
        let f = flags(chord.modifiers) | if shift { SHIFT } else { 0 };
        Ok((code as u16, f))
    }

    const fn named(key: Key) -> usize {
        match key {
            Key::Return => 36,
            Key::Tab => 48,
            Key::Space | Key::Char(_) => 49,
            Key::Backspace => 51,
            Key::Escape => 53,
            Key::ForwardDelete => 117,
            Key::Home => 115,
            Key::End => 119,
            Key::PageUp => 116,
            Key::PageDown => 121,
            Key::Left => 123,
            Key::Right => 124,
            Key::Down => 125,
            Key::Up => 126,
            Key::F(n) => F_CODES[(n.saturating_sub(1) as usize).min(11)],
        }
    }
}
