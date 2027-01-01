use core::fmt;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Marker {
    StartOfFrame(u8),
    DefineHuffmanTable,
    DefineArithmeticConditioning,
    Restart(u8),
    StartOfImage,
    EndOfImage,
    StartOfScan,
    DefineQuantizationTable,
    DefineNumberOfLines,
    DefineRestartInterval,
    Application(u8),
    Comment,
}

impl Marker {
    pub(crate) const fn from_byte(byte: u8) -> Option<Self> {
        Some(match byte {
            0xFE => Self::Comment,
            0xC0..=0xC2 => Self::StartOfFrame(byte - 0xC0),
            0xC4 => Self::DefineHuffmanTable,
            0xCC => Self::DefineArithmeticConditioning,
            0xD0..=0xD7 => Self::Restart(byte - 0xD0),
            0xD8 => Self::StartOfImage,
            0xD9 => Self::EndOfImage,
            0xDA => Self::StartOfScan,
            0xDB => Self::DefineQuantizationTable,
            0xDC => Self::DefineNumberOfLines,
            0xDD => Self::DefineRestartInterval,
            0xE0..=0xE2 | 0xED | 0xEE => Self::Application(byte - 0xE0),
            _ => return None,
        })
    }
}

impl fmt::Debug for Marker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StartOfFrame(n) => write!(f, "SOF({n})"),
            Self::DefineHuffmanTable => f.write_str("DHT"),
            Self::DefineArithmeticConditioning => f.write_str("DAC"),
            Self::Restart(n) => write!(f, "RST({n})"),
            Self::StartOfImage => f.write_str("SOI"),
            Self::EndOfImage => f.write_str("EOI"),
            Self::StartOfScan => f.write_str("SOS"),
            Self::DefineQuantizationTable => f.write_str("DQT"),
            Self::DefineNumberOfLines => f.write_str("DNL"),
            Self::DefineRestartInterval => f.write_str("DRI"),
            Self::Application(n) => write!(f, "APP({n})"),
            Self::Comment => f.write_str("COM"),
        }
    }
}
