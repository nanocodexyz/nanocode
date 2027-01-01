mod tables;

use tables::{LEAF_BITS, LEAVES, MIDDLE, MIDDLE_BITS, PROPERTIES, ROOT};

const LEAF_MASK: usize = (1 << LEAF_BITS) - 1;
const MIDDLE_MASK: usize = (1 << MIDDLE_BITS) - 1;
const SEL_EMOJI: u8 = 1;
const SEL_TEXT: u8 = 2;
const SEL_QUOTE: u8 = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum WidthKind {
    Zero,
    One,
    Two,
    Three,
    LineFeed,
    HebrewLetterLamed,
    JoiningGroupAlef,
    KhmerCoengEligibleLetter,
    BugineseLetterYa,
    TifinaghConsonant,
    LisuToneLetterMyaNaJeu,
    QuoteSelector,
    TextSelector,
    EmojiSelector,
    OldTurkicLetterOrkhonI,
    KiratRaiVowelSignE,
    KiratRaiVowelSignAi,
    RegionalIndicator,
    EmojiModifier,
    EmojiPresentation,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GraphemeCategory {
    Other,
    CarriageReturn,
    LineFeed,
    Control,
    Extend,
    ZeroWidthJoiner,
    RegionalIndicator,
    Prepend,
    SpacingMark,
    LeadingJamo,
    VowelJamo,
    TrailingJamo,
    LeadingVowelSyllable,
    LeadingVowelTrailingSyllable,
    ExtendedPictographic,
    ConjunctConsonant,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Conjunct {
    None,
    Linker,
    Extend,
}

struct Properties {
    width: WidthKind,
    grapheme: GraphemeCategory,
    conjunct: Conjunct,
    emoji_presentation_base: bool,
    narrow_text_presentation_base: bool,
    emoji_modifier_base: bool,
    joining_transparent: bool,
    ligature_transparent: bool,
}

#[inline]
fn properties(character: char) -> &'static Properties {
    let cp = character as usize;
    let mid = usize::from(ROOT[cp >> (LEAF_BITS + MIDDLE_BITS)]);
    let leaf = usize::from(MIDDLE[mid][(cp >> LEAF_BITS) & MIDDLE_MASK]);
    &PROPERTIES[usize::from(LEAVES[leaf][cp & LEAF_MASK])]
}

pub fn char_width(character: char) -> Option<usize> {
    if character.is_control() {
        return None;
    }
    if character.is_ascii() {
        return Some(1);
    }
    Some(properties(character).width.alone().0 as usize)
}

pub fn ellipsize(text: &str, width_max: usize) -> String {
    if width(text) <= width_max {
        return text.to_owned();
    }
    let Some(room) = width_max.checked_sub(1) else {
        return String::new();
    };
    let mut result = String::new();
    let mut used = 0;
    for grapheme in graphemes(text) {
        used += width(grapheme);
        if used > room {
            break;
        }
        result.push_str(grapheme);
    }
    result.push('…');
    result
}

pub fn ellipsize_start(text: &str, width_max: usize) -> String {
    if width(text) <= width_max {
        return text.to_owned();
    }
    let Some(room) = width_max.checked_sub(1) else {
        return String::new();
    };
    let mut used = 0;
    let mut start = text.len();
    for (offset, grapheme) in grapheme_indices(text).rev() {
        used += width(grapheme);
        if used > room {
            break;
        }
        start = offset;
    }
    format!("…{}", &text[start..])
}

pub fn width(text: &str) -> usize {
    if text.is_ascii() {
        return ascii_width(text.as_bytes(), Following::Plain);
    }
    let mut chars = text.chars();
    let mut total = 0_usize;
    let mut following = Following::Plain;
    while let Some(character) = chars.next_back() {
        if character.is_ascii() && !following.has_selector(SEL_EMOJI) {
            let before = chars.as_str().as_bytes();
            let start = before
                .iter()
                .rposition(|b| !b.is_ascii())
                .map_or(0, |i| i + 1);
            let run = &text.as_bytes()[start..=before.len()];
            total += ascii_width(run, following);
            following = if run[0] == b'\n' {
                Following::LineFeed
            } else {
                Following::Plain
            };
            chars = text[..start].chars();
            continue;
        }
        let (cols, next) = step(character, following);
        total = total.checked_add_signed(cols).expect("width underflow");
        following = next;
    }
    total
}

fn ascii_width(run: &[u8], following: Following) -> usize {
    let joined = memchr::memchr_iter(b'\r', run)
        .filter(|&i| run.get(i + 1) == Some(&b'\n'))
        .count();
    let joined_last = run.last() == Some(&b'\r') && following == Following::LineFeed;
    run.len() - joined - usize::from(joined_last)
}

impl WidthKind {
    #[inline]
    const fn alone(self) -> (isize, Following) {
        match self {
            Self::Zero => (0, Following::Plain),
            Self::One => (1, Following::Plain),
            Self::Two => (2, Following::Plain),
            Self::Three => (3, Following::Plain),
            Self::LineFeed => (1, Following::LineFeed),
            Self::HebrewLetterLamed => (1, Following::Ligature(Ligature::HebrewLamed, 0)),
            Self::JoiningGroupAlef => (1, Following::Ligature(Ligature::Alef, 0)),
            Self::KhmerCoengEligibleLetter => (1, Following::Ligature(Ligature::Khmer, 0)),
            Self::BugineseLetterYa => (1, Following::Ligature(Ligature::BugineseYa, 0)),
            Self::TifinaghConsonant => (1, Following::Ligature(Ligature::Tifinagh, 0)),
            Self::LisuToneLetterMyaNaJeu => (1, Following::Ligature(Ligature::Lisu, 0)),
            Self::QuoteSelector => (0, Following::QuoteSelector),
            Self::TextSelector => (0, Following::TextSelector),
            Self::EmojiSelector => (0, Following::EmojiSelector),
            Self::OldTurkicLetterOrkhonI => (1, Following::Ligature(Ligature::OldTurkic, 0)),
            Self::KiratRaiVowelSignE => (1, Following::KiratE),
            Self::KiratRaiVowelSignAi => (1, Following::KiratAi),
            Self::RegionalIndicator => (1, Following::RegionalIndicator),
            Self::EmojiModifier => (2, Following::EmojiModifier),
            Self::EmojiPresentation => (2, Following::EmojiPresentation),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ligature {
    Alef,
    HebrewLamed,
    JoinedHebrewLamed,
    BugineseYa,
    JoinedBugineseYa,
    BugineseVowelIYa,
    Tifinagh,
    JoinedTifinagh,
    TifinaghJoiner,
    Lisu,
    OldTurkic,
    JoinedOldTurkic,
    Khmer,
}

impl Ligature {
    const fn joined(self) -> Self {
        match self {
            Self::HebrewLamed => Self::JoinedHebrewLamed,
            Self::BugineseYa => Self::JoinedBugineseYa,
            Self::Tifinagh => Self::JoinedTifinagh,
            Self::OldTurkic => Self::JoinedOldTurkic,
            other => other,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TagRun {
    Letters(u8),
    Digits(u8),
}

impl TagRun {
    const fn letter(self) -> Option<Self> {
        match self {
            Self::Letters(n) if n < 6 => Some(Self::Letters(n + 1)),
            _ => None,
        }
    }

    const fn digit(self) -> Option<Self> {
        match self {
            Self::Letters(n) if n <= 4 => Some(Self::Digits(1)),
            Self::Digits(n) if n < 3 => Some(Self::Digits(n + 1)),
            _ => None,
        }
    }

    const fn completes_flag(self) -> bool {
        matches!(self, Self::Letters(3..=6) | Self::Digits(3))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Following {
    Plain,
    LineFeed,
    EmojiModifier,
    RegionalIndicator,
    RegionalIndicators,
    EmojiPresentation,
    JoinedEmoji,
    JoinedKeycap,
    SelectedJoinedEmoji,
    JoinedRegionalIndicator,
    EvenJoinedRegionalIndicators,
    OddJoinedRegionalIndicators,
    Tag(TagRun),
    KiratE,
    KiratAi,
    EmojiSelector,
    TextSelector,
    QuoteSelector,
    Ligature(Ligature, u8),
}

impl Following {
    const fn has_selector(self, mask: u8) -> bool {
        match self {
            Self::EmojiSelector | Self::SelectedJoinedEmoji => mask == SEL_EMOJI,
            Self::TextSelector => mask == SEL_TEXT,
            Self::QuoteSelector => mask == SEL_QUOTE,
            Self::Ligature(_, sel) => (sel & mask) != 0,
            _ => false,
        }
    }

    const fn set_selector(self, mask: u8) -> Self {
        match self {
            Self::Ligature(lig, sel) => Self::Ligature(lig, sel | mask),
            Self::JoinedEmoji | Self::JoinedKeycap if mask == SEL_EMOJI => {
                Self::SelectedJoinedEmoji
            }
            _ => match mask {
                SEL_EMOJI => Self::EmojiSelector,
                SEL_TEXT => Self::TextSelector,
                _ => Self::QuoteSelector,
            },
        }
    }

    const fn clear_selector(self, mask: u8) -> Self {
        match self {
            Self::Ligature(lig, sel) => Self::Ligature(lig, sel & !mask),
            _ if mask == SEL_EMOJI => Self::Plain,
            Self::TextSelector if mask == SEL_TEXT => Self::Plain,
            Self::QuoteSelector if mask == SEL_QUOTE => Self::Plain,
            other => other,
        }
    }
}

#[inline]
fn step(ch: char, mut following: Following) -> (isize, Following) {
    if following == Following::Plain && ch > '\u{A0}' {
        return properties(ch).width.alone();
    }
    if following.has_selector(SEL_EMOJI) {
        if properties(ch).emoji_presentation_base {
            let cols = if following == Following::SelectedJoinedEmoji {
                0
            } else {
                2
            };
            return (cols, Following::EmojiPresentation);
        }
        following = following.clear_selector(SEL_EMOJI);
    }
    if ch <= '\u{A0}' {
        return match ch {
            '\n' => (1, Following::LineFeed),
            '\r' if following == Following::LineFeed => (0, Following::Plain),
            _ => (1, Following::Plain),
        };
    }
    let props = properties(ch);
    if following != Following::Plain
        && let Some(result) = sequence_step(ch, props, following)
    {
        return result;
    }
    props.width.alone()
}

#[inline]
fn sequence_step(
    ch: char,
    props: &Properties,
    mut following: Following,
) -> Option<(isize, Following)> {
    match ch {
        '\u{FE0F}' => return Some((0, following.set_selector(SEL_EMOJI))),
        '\u{FE01}' => return Some((0, following.set_selector(SEL_QUOTE))),
        '\u{FE0E}' => return Some((0, following.set_selector(SEL_TEXT))),
        _ => {}
    }
    if following.has_selector(SEL_TEXT) {
        if props.narrow_text_presentation_base {
            return Some((1, Following::Plain));
        }
        following = following.clear_selector(SEL_TEXT);
    } else if following.has_selector(SEL_QUOTE) {
        if matches!(ch, '\u{2018}' | '\u{2019}' | '\u{201C}' | '\u{201D}') {
            return Some((2, Following::Plain));
        }
        following = following.clear_selector(SEL_QUOTE);
    }
    if let Following::Ligature(lig, sel) = following {
        if lig != Ligature::Alef {
            if ch == '\u{200D}' {
                return Some((0, Following::Ligature(lig.joined(), sel)));
            }
            if props.ligature_transparent {
                return Some((0, following));
            }
        }
        return (sel == 0).then(|| ligature_step(ch, props, lig)).flatten();
    }
    emoji_step(ch, props, following)
}

fn ligature_step(ch: char, props: &Properties, lig: Ligature) -> Option<(isize, Following)> {
    let tifinagh = matches!(ch, '\u{2D31}'..='\u{2D65}' | '\u{2D6F}');
    match lig {
        Ligature::Alef
            if matches!(
                ch,
                '\u{644}' | '\u{6B5}'..='\u{6B8}' | '\u{76A}' | '\u{8A6}' | '\u{8C7}'
            ) =>
        {
            Some((0, Following::Plain))
        }
        Ligature::Alef if props.joining_transparent => {
            Some((0, Following::Ligature(Ligature::Alef, 0)))
        }
        Ligature::JoinedHebrewLamed if ch == '\u{5D0}' => Some((0, Following::Plain)),
        Ligature::Khmer if ch == '\u{17D2}' => Some((-1, Following::Plain)),
        Ligature::JoinedBugineseYa if ch == '\u{1A17}' => {
            Some((0, Following::Ligature(Ligature::BugineseVowelIYa, 0)))
        }
        Ligature::BugineseVowelIYa if ch == '\u{1A15}' => Some((0, Following::Plain)),
        Ligature::Tifinagh | Ligature::JoinedTifinagh if ch == '\u{2D7F}' => {
            Some((1, Following::Ligature(Ligature::TifinaghJoiner, 0)))
        }
        Ligature::JoinedTifinagh if tifinagh => Some((0, Following::Plain)),
        Ligature::TifinaghJoiner if tifinagh => Some((-1, Following::Plain)),
        Ligature::Lisu if matches!(ch, '\u{A4F8}'..='\u{A4FB}') => Some((0, Following::Plain)),
        Ligature::JoinedOldTurkic if ch == '\u{10C32}' => Some((0, Following::Plain)),
        _ => None,
    }
}

#[inline]
fn emoji_step(ch: char, props: &Properties, following: Following) -> Option<(isize, Following)> {
    let ri = matches!(ch, '\u{1F1E6}'..='\u{1F1FF}');
    match following {
        Following::EmojiModifier if props.emoji_modifier_base => {
            Some((0, Following::EmojiPresentation))
        }
        Following::RegionalIndicator | Following::RegionalIndicators if ri => {
            Some((1, Following::RegionalIndicators))
        }
        Following::EmojiPresentation
        | Following::RegionalIndicators
        | Following::EvenJoinedRegionalIndicators
        | Following::OddJoinedRegionalIndicators
        | Following::EmojiModifier
            if ch == '\u{200D}' =>
        {
            Some((0, Following::JoinedEmoji))
        }
        Following::JoinedEmoji => match ch {
            '\u{20E3}' => Some((0, Following::JoinedKeycap)),
            _ if ri => Some((1, Following::JoinedRegionalIndicator)),
            '\u{1F3FB}'..='\u{1F3FF}' => Some((0, Following::EmojiModifier)),
            '\u{E007F}' => Some((0, Following::Tag(TagRun::Letters(0)))),
            _ if props.width == WidthKind::EmojiPresentation => {
                Some((0, Following::EmojiPresentation))
            }
            _ => None,
        },
        Following::JoinedRegionalIndicator | Following::OddJoinedRegionalIndicators if ri => {
            Some((-1, Following::EvenJoinedRegionalIndicators))
        }
        Following::EvenJoinedRegionalIndicators if ri => {
            Some((3, Following::OddJoinedRegionalIndicators))
        }
        Following::Tag(run) => match ch {
            '\u{E0061}'..='\u{E007A}' => run.letter().map(|r| (0, Following::Tag(r))),
            '\u{E0030}'..='\u{E0039}' => run.digit().map(|r| (0, Following::Tag(r))),
            '\u{1F3F4}' if run.completes_flag() => Some((0, Following::EmojiPresentation)),
            _ => None,
        },
        Following::KiratE => match ch {
            '\u{16D63}' | '\u{16D69}' => Some((0, Following::Plain)),
            '\u{16D67}' => Some((0, Following::KiratAi)),
            '\u{16D68}' => Some((1, Following::KiratE)),
            _ => None,
        },
        Following::KiratAi if ch == '\u{16D63}' => Some((0, Following::Plain)),
        _ => None,
    }
}

pub const fn graphemes(text: &str) -> Graphemes<'_> {
    Graphemes {
        text,
        front: 0,
        back: text.len(),
    }
}

pub const fn grapheme_indices(text: &str) -> GraphemeIndices<'_> {
    GraphemeIndices {
        graphemes: graphemes(text),
    }
}

#[derive(Clone, Debug)]
pub struct Graphemes<'a> {
    text: &'a str,
    front: usize,
    back: usize,
}

impl<'a> Iterator for Graphemes<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        if self.front == self.back {
            return None;
        }
        let start = self.front;
        let end = grapheme_end(self.text, start);
        assert!(end <= self.back);
        self.front = end;
        Some(&self.text[start..end])
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.back - self.front;
        (remaining.min(1), Some(remaining))
    }
}

impl<'a> DoubleEndedIterator for Graphemes<'a> {
    fn next_back(&mut self) -> Option<&'a str> {
        if self.front == self.back {
            return None;
        }
        let end = self.back;
        let start = grapheme_start(self.text, end);
        assert!(start >= self.front);
        self.back = start;
        Some(&self.text[start..end])
    }
}

#[derive(Clone, Debug)]
pub struct GraphemeIndices<'a> {
    graphemes: Graphemes<'a>,
}

impl<'a> Iterator for GraphemeIndices<'a> {
    type Item = (usize, &'a str);

    fn next(&mut self) -> Option<(usize, &'a str)> {
        let start = self.graphemes.front;
        self.graphemes.next().map(|g| (start, g))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.graphemes.size_hint()
    }
}

impl<'a> DoubleEndedIterator for GraphemeIndices<'a> {
    fn next_back(&mut self) -> Option<(usize, &'a str)> {
        let g = self.graphemes.next_back()?;
        Some((self.graphemes.back, g))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pair {
    Break,
    Join,
    Conjunct,
    Pictograph,
    RegionalIndicator,
}

const fn pair(previous: &Properties, next: &Properties) -> Pair {
    use GraphemeCategory::*;
    match (previous.grapheme, next.grapheme) {
        (CarriageReturn, LineFeed) => Pair::Join,
        (Control | CarriageReturn | LineFeed, _) | (_, Control | CarriageReturn | LineFeed) => {
            Pair::Break
        }
        (
            LeadingJamo,
            LeadingJamo | VowelJamo | LeadingVowelSyllable | LeadingVowelTrailingSyllable,
        )
        | (LeadingVowelSyllable | VowelJamo, VowelJamo | TrailingJamo)
        | (LeadingVowelTrailingSyllable | TrailingJamo, TrailingJamo)
        | (_, Extend | ZeroWidthJoiner | SpacingMark)
        | (Prepend, _) => Pair::Join,
        (_, ConjunctConsonant) => Pair::Conjunct,
        (ZeroWidthJoiner, ExtendedPictographic) => Pair::Pictograph,
        (RegionalIndicator, RegionalIndicator) => Pair::RegionalIndicator,
        _ => Pair::Break,
    }
}

fn grapheme_end(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    let first = bytes[start];
    if first.is_ascii() {
        match bytes.get(start + 1) {
            None => return start + 1,
            Some(&next) if next.is_ascii() => {
                return start + 1 + usize::from(first == b'\r' && next == b'\n');
            }
            Some(_) => {}
        }
    }
    let mut chars = text[start..].char_indices();
    let (_, first) = chars.next().expect("grapheme start");
    let mut prev = properties(first);
    let mut ri_odd = false;
    let mut picto = 0_u8;
    let mut conjunct = 0_u8;
    let advance = |p: &Properties, ri_odd: &mut bool, picto: &mut u8, conjunct: &mut u8| {
        *ri_odd = p.grapheme == GraphemeCategory::RegionalIndicator && !*ri_odd;
        *picto = match (p.grapheme, *picto) {
            (GraphemeCategory::ExtendedPictographic, _) | (GraphemeCategory::Extend, 1) => 1,
            (GraphemeCategory::ZeroWidthJoiner, 1) => 2,
            _ => 0,
        };
        *conjunct = match p.conjunct {
            Conjunct::Linker => {
                if *conjunct == 0 {
                    0
                } else {
                    2
                }
            }
            Conjunct::Extend => *conjunct,
            Conjunct::None if p.grapheme == GraphemeCategory::ConjunctConsonant => 1,
            Conjunct::None => 0,
        };
    };
    advance(prev, &mut ri_odd, &mut picto, &mut conjunct);
    for (offset, ch) in chars {
        let next = properties(ch);
        let breaks = match pair(prev, next) {
            Pair::Break => true,
            Pair::Join => false,
            Pair::Conjunct => conjunct != 2,
            Pair::Pictograph => picto != 2,
            Pair::RegionalIndicator => !ri_odd,
        };
        if breaks {
            return start + offset;
        }
        advance(next, &mut ri_odd, &mut picto, &mut conjunct);
        prev = next;
    }
    text.len()
}

fn grapheme_start(text: &str, end: usize) -> usize {
    let bytes = text.as_bytes();
    assert!(end > 0);
    if bytes[end - 1].is_ascii() {
        match end.checked_sub(2).map(|i| bytes[i]) {
            None => return 0,
            Some(before) if before.is_ascii() => {
                return end - 1 - usize::from(before == b'\r' && bytes[end - 1] == b'\n');
            }
            Some(_) => {}
        }
    }
    for (offset, _) in text[..end].char_indices().rev() {
        if offset == 0 || is_boundary(text, offset) {
            return offset;
        }
    }
    0
}

fn is_boundary(text: &str, offset: usize) -> bool {
    let before = &text[..offset];
    let prev = properties(before.chars().next_back().expect("prev char"));
    let next = properties(text[offset..].chars().next().expect("next char"));
    match pair(prev, next) {
        Pair::Break => true,
        Pair::Join => false,
        Pair::Conjunct => {
            let mut linkers = 0_usize;
            for ch in before.chars().rev() {
                let p = properties(ch);
                match p.conjunct {
                    Conjunct::Linker => linkers += 1,
                    Conjunct::Extend => {}
                    Conjunct::None => {
                        return !(linkers > 0 && p.grapheme == GraphemeCategory::ConjunctConsonant);
                    }
                }
            }
            true
        }
        Pair::Pictograph => {
            let mut chars = before.chars().rev();
            let joiner = chars.next().expect("joiner");
            assert!(properties(joiner).grapheme == GraphemeCategory::ZeroWidthJoiner);
            for ch in chars {
                match properties(ch).grapheme {
                    GraphemeCategory::Extend => {}
                    GraphemeCategory::ExtendedPictographic => return false,
                    _ => return true,
                }
            }
            true
        }
        Pair::RegionalIndicator => before
            .chars()
            .rev()
            .take_while(|&ch| properties(ch).grapheme == GraphemeCategory::RegionalIndicator)
            .count()
            .is_multiple_of(2),
    }
}
