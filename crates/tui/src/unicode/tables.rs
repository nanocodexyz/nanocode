use super::{Conjunct, GraphemeCategory, Properties, WidthKind};

pub(super) const LEAF_BITS: u32 = 7;
pub(super) const MIDDLE_BITS: u32 = 5;

const DATA: &[u8] = include_bytes!("tables.bin");
const PROPERTIES_COUNT: usize = 53;
const PROPERTIES_BYTES: usize = PROPERTIES_COUNT * 2;
const ROOT_BYTES: usize = 272;
const MIDDLE_BYTES: usize = 24 * 32;

const fn section(start: usize, len: usize) -> &'static [u8] {
    DATA.split_at(start).1.split_at(len).0
}

pub(super) static PROPERTIES: [Properties; PROPERTIES_COUNT] = decode_properties();
pub(super) const ROOT: &[u8] = section(PROPERTIES_BYTES, ROOT_BYTES);
pub(super) const MIDDLE: &[[u8; 32]] = section(PROPERTIES_BYTES + ROOT_BYTES, MIDDLE_BYTES)
    .as_chunks::<32>()
    .0;
pub(super) const LEAVES: &[[u8; 128]] = DATA
    .split_at(PROPERTIES_BYTES + ROOT_BYTES + MIDDLE_BYTES)
    .1
    .as_chunks::<128>()
    .0;

const fn decode_width(code: u16) -> WidthKind {
    match code {
        0 => WidthKind::Zero,
        1 => WidthKind::One,
        2 => WidthKind::Two,
        3 => WidthKind::Three,
        4 => WidthKind::LineFeed,
        5 => WidthKind::HebrewLetterLamed,
        6 => WidthKind::JoiningGroupAlef,
        7 => WidthKind::KhmerCoengEligibleLetter,
        8 => WidthKind::BugineseLetterYa,
        9 => WidthKind::TifinaghConsonant,
        10 => WidthKind::LisuToneLetterMyaNaJeu,
        11 => WidthKind::QuoteSelector,
        12 => WidthKind::TextSelector,
        13 => WidthKind::EmojiSelector,
        14 => WidthKind::OldTurkicLetterOrkhonI,
        15 => WidthKind::KiratRaiVowelSignE,
        16 => WidthKind::KiratRaiVowelSignAi,
        17 => WidthKind::RegionalIndicator,
        18 => WidthKind::EmojiModifier,
        19 => WidthKind::EmojiPresentation,
        _ => panic!("invalid width kind"),
    }
}

const fn decode_grapheme(code: u16) -> GraphemeCategory {
    match code {
        0 => GraphemeCategory::Other,
        1 => GraphemeCategory::CarriageReturn,
        2 => GraphemeCategory::LineFeed,
        3 => GraphemeCategory::Control,
        4 => GraphemeCategory::Extend,
        5 => GraphemeCategory::ZeroWidthJoiner,
        6 => GraphemeCategory::RegionalIndicator,
        7 => GraphemeCategory::Prepend,
        8 => GraphemeCategory::SpacingMark,
        9 => GraphemeCategory::LeadingJamo,
        10 => GraphemeCategory::VowelJamo,
        11 => GraphemeCategory::TrailingJamo,
        12 => GraphemeCategory::LeadingVowelSyllable,
        13 => GraphemeCategory::LeadingVowelTrailingSyllable,
        14 => GraphemeCategory::ExtendedPictographic,
        15 => GraphemeCategory::ConjunctConsonant,
        _ => panic!("invalid grapheme category"),
    }
}

const fn decode_conjunct(code: u16) -> Conjunct {
    match code {
        0 => Conjunct::None,
        1 => Conjunct::Linker,
        2 => Conjunct::Extend,
        _ => panic!("invalid conjunct"),
    }
}

const fn decode_property(packed: u16) -> Properties {
    Properties {
        width: decode_width(packed & 0x1F),
        grapheme: decode_grapheme((packed >> 5) & 0x0F),
        conjunct: decode_conjunct((packed >> 9) & 0x03),
        emoji_presentation_base: ((packed >> 11) & 1) != 0,
        narrow_text_presentation_base: ((packed >> 12) & 1) != 0,
        emoji_modifier_base: ((packed >> 13) & 1) != 0,
        joining_transparent: ((packed >> 14) & 1) != 0,
        ligature_transparent: ((packed >> 15) & 1) != 0,
    }
}

const fn decode_properties() -> [Properties; PROPERTIES_COUNT] {
    let raw = DATA.split_at(PROPERTIES_BYTES).0.as_chunks::<2>().0;
    let mut output = [const { decode_property(0) }; PROPERTIES_COUNT];
    let mut index = 0;
    while index < PROPERTIES_COUNT {
        output[index] = decode_property(u16::from_le_bytes(raw[index]));
        index += 1;
    }
    output
}
