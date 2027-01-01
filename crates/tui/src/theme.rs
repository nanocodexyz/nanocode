use crate::ui::style::Color;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::str::FromStr;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    #[default]
    Auto,
    Light,
    Dark,
}

impl ThemeMode {
    pub const ALL: [Self; 3] = [Self::Auto, Self::Light, Self::Dark];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ColorScheme {
    Light,
    Dark,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Theme {
    mode: ThemeMode,
    light: ThemePalette,
    dark: ThemePalette,
    markers: bool,
    turn_stats: bool,
    placeholder: bool,
    traces: bool,
    user_markdown: bool,
    #[serde(skip)]
    system_scheme: ColorScheme,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct ThemePalette {
    text: ThemeColor,
    border: ThemeColor,
    muted: ThemeColor,
    accent: ThemeColor,
    code_text: ThemeColor,
    code_background: ThemeColor,
    thinking_low: ThemeColor,
    thinking_medium: ThemeColor,
    thinking_high: ThemeColor,
    thinking_xhigh: ThemeColor,
    thinking_max: ThemeColor,
    tier: ThemeColor,
    user_background: ThemeColor,
    tool_background: ThemeColor,
    tool_success_background: ThemeColor,
    tool_failure_background: ThemeColor,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ThemeColor(Color);

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ThemeFields {
    mode: ThemeMode,
    light: PaletteFields,
    dark: PaletteFields,
    markers: Option<bool>,
    turn_stats: Option<bool>,
    placeholder: Option<bool>,
    traces: Option<bool>,
    user_markdown: Option<bool>,
    #[serde(flatten)]
    shared: PaletteFields,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PaletteFields {
    text: Option<ThemeColor>,
    border: Option<ThemeColor>,
    muted: Option<ThemeColor>,
    accent: Option<ThemeColor>,
    code_text: Option<ThemeColor>,
    code_background: Option<ThemeColor>,
    thinking_low: Option<ThemeColor>,
    thinking_medium: Option<ThemeColor>,
    thinking_high: Option<ThemeColor>,
    thinking_xhigh: Option<ThemeColor>,
    thinking_max: Option<ThemeColor>,
    tier: Option<ThemeColor>,
    user_background: Option<ThemeColor>,
    tool_background: Option<ThemeColor>,
    tool_success_background: Option<ThemeColor>,
    tool_failure_background: Option<ThemeColor>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ColorValue {
    Name(String),
    Index(u8),
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            mode: ThemeMode::Auto,
            light: ThemePalette::light(),
            dark: ThemePalette::dark(),
            markers: true,
            turn_stats: true,
            placeholder: true,
            traces: true,
            user_markdown: true,
            system_scheme: ColorScheme::Dark,
        }
    }
}

impl Theme {
    pub const fn mode(&self) -> ThemeMode {
        self.mode
    }
    pub const fn set_mode(&mut self, mode: ThemeMode) {
        self.mode = mode;
    }
    pub fn set_system_scheme(&mut self, scheme: ColorScheme) -> bool {
        if self.system_scheme == scheme {
            return false;
        }
        self.system_scheme = scheme;
        self.mode == ThemeMode::Auto
    }
    pub const fn markers(&self) -> bool {
        self.markers
    }
    pub const fn turn_stats(&self) -> bool {
        self.turn_stats
    }
    pub const fn placeholder(&self) -> bool {
        self.placeholder
    }
    pub const fn traces(&self) -> bool {
        self.traces
    }
    pub const fn user_markdown(&self) -> bool {
        self.user_markdown
    }
    pub const fn text(&self) -> Color {
        self.palette().text.0
    }
    pub const fn border(&self) -> Color {
        self.palette().border.0
    }
    pub const fn muted(&self) -> Color {
        self.palette().muted.0
    }
    pub const fn accent(&self) -> Color {
        self.palette().accent.0
    }
    pub const fn code_text(&self) -> Color {
        self.palette().code_text.0
    }
    pub const fn code_background(&self) -> Color {
        self.palette().code_background.0
    }
    pub const fn thinking_low(&self) -> Color {
        self.palette().thinking_low.0
    }
    pub const fn thinking_medium(&self) -> Color {
        self.palette().thinking_medium.0
    }
    pub const fn thinking_high(&self) -> Color {
        self.palette().thinking_high.0
    }
    pub const fn thinking_xhigh(&self) -> Color {
        self.palette().thinking_xhigh.0
    }
    pub const fn thinking_max(&self) -> Color {
        self.palette().thinking_max.0
    }
    pub const fn tier(&self) -> Color {
        self.palette().tier.0
    }
    pub const fn user_background(&self) -> Color {
        self.palette().user_background.0
    }
    pub const fn tool_background(&self) -> Color {
        self.palette().tool_background.0
    }
    pub const fn tool_success_background(&self) -> Color {
        self.palette().tool_success_background.0
    }
    pub const fn tool_failure_background(&self) -> Color {
        self.palette().tool_failure_background.0
    }

    const fn palette(&self) -> &ThemePalette {
        match (self.mode, self.system_scheme) {
            (ThemeMode::Light, _) | (ThemeMode::Auto, ColorScheme::Light) => &self.light,
            _ => &self.dark,
        }
    }
}

impl ThemePalette {
    const fn dark() -> Self {
        Self {
            text: ThemeColor(Color::Reset),
            border: ThemeColor(Color::DarkGray),
            muted: ThemeColor(Color::DarkGray),
            accent: ThemeColor(Color::Blue),
            code_text: ThemeColor(Color::Rgb(0xD7, 0xD7, 0xD7)),
            code_background: ThemeColor(Color::Rgb(0x26, 0x26, 0x26)),
            thinking_low: ThemeColor(Color::Gray),
            thinking_medium: ThemeColor(Color::Cyan),
            thinking_high: ThemeColor(Color::Yellow),
            tier: ThemeColor(Color::Yellow),
            thinking_xhigh: ThemeColor(Color::Red),
            thinking_max: ThemeColor(Color::Magenta),
            user_background: ThemeColor(Color::Reset),
            tool_background: ThemeColor(Color::Reset),
            tool_success_background: ThemeColor(Color::Reset),
            tool_failure_background: ThemeColor(Color::Reset),
        }
    }

    const fn light() -> Self {
        Self {
            code_text: ThemeColor(Color::Rgb(0x26, 0x26, 0x26)),
            code_background: ThemeColor(Color::Rgb(0xEE, 0xEE, 0xEE)),
            thinking_low: ThemeColor(Color::DarkGray),
            thinking_medium: ThemeColor(Color::Rgb(0x00, 0x78, 0x78)),
            thinking_high: ThemeColor(Color::Rgb(0x9A, 0x67, 0x00)),
            tier: ThemeColor(Color::Rgb(0x9A, 0x67, 0x00)),
            ..Self::dark()
        }
    }

    fn apply(&mut self, f: &PaletteFields) {
        let set = |dst: &mut ThemeColor, src: Option<ThemeColor>| {
            if let Some(v) = src {
                *dst = v;
            }
        };
        set(&mut self.text, f.text);
        set(&mut self.border, f.border);
        set(&mut self.muted, f.muted);
        set(&mut self.accent, f.accent);
        set(&mut self.code_text, f.code_text);
        set(&mut self.code_background, f.code_background);
        set(&mut self.thinking_low, f.thinking_low);
        set(&mut self.thinking_medium, f.thinking_medium);
        set(&mut self.thinking_high, f.thinking_high);
        set(&mut self.thinking_xhigh, f.thinking_xhigh);
        set(&mut self.thinking_max, f.thinking_max);
        set(&mut self.tier, f.tier);
        set(&mut self.user_background, f.user_background);
        set(&mut self.tool_background, f.tool_background);
        set(&mut self.tool_success_background, f.tool_success_background);
        set(&mut self.tool_failure_background, f.tool_failure_background);
    }
}

impl<'de> Deserialize<'de> for Theme {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let f = ThemeFields::deserialize(deserializer)?;
        let (mut light, mut dark) = (ThemePalette::light(), ThemePalette::dark());
        light.apply(&f.shared);
        light.apply(&f.light);
        dark.apply(&f.shared);
        dark.apply(&f.dark);
        Ok(Self {
            mode: f.mode,
            light,
            dark,
            markers: f.markers.unwrap_or(true),
            turn_stats: f.turn_stats.unwrap_or(true),
            placeholder: f.placeholder.unwrap_or(true),
            traces: f.traces.unwrap_or(true),
            user_markdown: f.user_markdown.unwrap_or(true),
            system_scheme: ColorScheme::Dark,
        })
    }
}

impl<'de> Deserialize<'de> for ThemeColor {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match ColorValue::deserialize(deserializer)? {
            ColorValue::Name(v) => Color::from_str(&v)
                .map(Self)
                .map_err(|_| de::Error::custom(format!("invalid terminal color `{v}`"))),
            ColorValue::Index(v) => Ok(Self(Color::Indexed(v))),
        }
    }
}

impl Serialize for ThemeColor {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let named = match self.0 {
            Color::Reset => "reset",
            Color::Black => "black",
            Color::Red => "red",
            Color::Green => "green",
            Color::Yellow => "yellow",
            Color::Blue => "blue",
            Color::Magenta => "magenta",
            Color::Cyan => "cyan",
            Color::Gray => "gray",
            Color::DarkGray => "dark-gray",
            Color::LightRed => "light-red",
            Color::LightGreen => "light-green",
            Color::LightYellow => "light-yellow",
            Color::LightBlue => "light-blue",
            Color::LightMagenta => "light-magenta",
            Color::LightCyan => "light-cyan",
            Color::White => "white",
            Color::Rgb(r, g, b) => {
                return serializer.serialize_str(&format!("#{r:02X}{g:02X}{b:02X}"));
            }
            Color::Indexed(i) => return serializer.serialize_str(&i.to_string()),
        };
        serializer.serialize_str(named)
    }
}
