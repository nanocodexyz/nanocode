#[cfg(feature = "unicode-regex")]
use std::sync::LazyLock;

#[cfg(feature = "unicode-regex")]
use super::properties::{
    CASE_FOLDS, PROPERTY_RANGES, TABLE_OFFSETS, binary_property, general_category, script,
};
use super::set::{CodePointSet, Interval};

pub(super) const WORD_CHARACTERS: [Interval; 4] = [
    Interval::new('0' as u32, '9' as u32),
    Interval::new('A' as u32, 'Z' as u32),
    Interval::new('_' as u32, '_' as u32),
    Interval::new('a' as u32, 'z' as u32),
];

pub(super) const DIGITS: [Interval; 1] = [Interval::new('0' as u32, '9' as u32)];

pub(super) const WHITE_SPACE: [Interval; 9] = [
    Interval::new(0x0009, 0x000C),
    Interval::new(0x0020, 0x0020),
    Interval::new(0x00A0, 0x00A0),
    Interval::new(0x1680, 0x1680),
    Interval::new(0x2000, 0x200A),
    Interval::new(0x202F, 0x202F),
    Interval::new(0x205F, 0x205F),
    Interval::new(0x3000, 0x3000),
    Interval::new(0xFEFF, 0xFEFF),
];

pub(super) const LINE_TERMINATORS: [Interval; 3] = [
    Interval::new(0x000A, 0x000A),
    Interval::new(0x000D, 0x000D),
    Interval::new(0x2028, 0x2029),
];

#[derive(Clone, Copy, Debug)]
pub(super) enum PropertyName {
    GeneralCategory,
    Script,
    ScriptExtensions,
}

pub(super) fn property_name(name: &str) -> Option<PropertyName> {
    match name {
        "General_Category" | "gc" => Some(PropertyName::GeneralCategory),
        "Script" | "sc" => Some(PropertyName::Script),
        "Script_Extensions" | "scx" => Some(PropertyName::ScriptExtensions),
        _ => None,
    }
}

#[cfg(feature = "unicode-regex")]
pub(super) fn property(value: &str, name: Option<PropertyName>) -> Option<CodePointSet> {
    let table = match name {
        Some(PropertyName::GeneralCategory) => general_category(value)?,
        Some(PropertyName::Script) => script(value)?.0,
        Some(PropertyName::ScriptExtensions) => script(value)?.1,
        None => binary_property(value).or_else(|| general_category(value))?,
    };
    let (first, end) = (
        TABLE_OFFSETS[table] as usize,
        TABLE_OFFSETS[table + 1] as usize,
    );
    let intervals = (first..end)
        .map(|p| {
            Interval::new(
                read_word(&PROPERTY_RANGES, p * 2),
                read_word(&PROPERTY_RANGES, p * 2 + 1),
            )
        })
        .collect();
    Some(CodePointSet::from_sorted(intervals))
}

#[cfg(not(feature = "unicode-regex"))]
pub(super) fn property(_value: &str, _name: Option<PropertyName>) -> Option<CodePointSet> {
    None
}

#[cfg(feature = "unicode-regex")]
fn read_word(bytes: &[u8], index: usize) -> u32 {
    let start = index * 4;
    u32::from_le_bytes(bytes[start..start + 4].try_into().expect("whole word"))
}

#[cfg(feature = "unicode-regex")]
fn table_contains(name: &str, cp: u32) -> bool {
    let table = binary_property(name).expect("binary property");
    let (mut low, mut high) = (
        TABLE_OFFSETS[table] as usize,
        TABLE_OFFSETS[table + 1] as usize,
    );
    let end = high;
    while low < high {
        let mid = low + (high - low) / 2;
        if read_word(&PROPERTY_RANGES, mid * 2 + 1) < cp {
            low = mid + 1;
        } else {
            high = mid;
        }
    }
    low < end && read_word(&PROPERTY_RANGES, low * 2) <= cp
}

#[cfg(feature = "unicode-regex")]
pub(super) fn is_identifier_start(cp: u32) -> bool {
    table_contains("ID_Start", cp)
}

#[cfg(not(feature = "unicode-regex"))]
pub(super) const fn is_identifier_start(cp: u32) -> bool {
    matches!(cp, 0x41..=0x5A | 0x61..=0x7A)
}

#[cfg(feature = "unicode-regex")]
pub(super) fn is_identifier_continue(cp: u32) -> bool {
    table_contains("ID_Continue", cp)
}

#[cfg(not(feature = "unicode-regex"))]
pub(super) const fn is_identifier_continue(cp: u32) -> bool {
    is_word_character(cp)
}

#[cfg(feature = "unicode-regex")]
fn decode_folds(source_first: bool) -> Box<[(u32, u32)]> {
    assert_eq!(CASE_FOLDS.len() % 8, 0);
    let mut pairs: Vec<(u32, u32)> = (0..CASE_FOLDS.len() / 8)
        .map(|i| {
            let (s, t) = (
                read_word(CASE_FOLDS, i * 2),
                read_word(CASE_FOLDS, i * 2 + 1),
            );
            if source_first { (s, t) } else { (t, s) }
        })
        .collect();
    pairs.sort_unstable();
    pairs.into_boxed_slice()
}

#[cfg(feature = "unicode-regex")]
static FOLDS_BY_SOURCE: LazyLock<Box<[(u32, u32)]>> = LazyLock::new(|| decode_folds(true));
#[cfg(feature = "unicode-regex")]
static FOLDS_BY_TARGET: LazyLock<Box<[(u32, u32)]>> = LazyLock::new(|| decode_folds(false));

#[cfg(feature = "unicode-regex")]
fn keyed_between(pairs: &[(u32, u32)], first: u32, last: u32) -> &[(u32, u32)] {
    let start = pairs.partition_point(|&(k, _)| k < first);
    let end = pairs.partition_point(|&(k, _)| k <= last);
    &pairs[start..end]
}

#[cfg(feature = "unicode-regex")]
fn singletons(mut cps: Vec<u32>) -> CodePointSet {
    cps.sort_unstable();
    cps.dedup();
    let intervals: Vec<Interval> = cps.into_iter().map(|c| Interval::new(c, c)).collect();
    CodePointSet::from_intervals(&intervals)
}

#[cfg(feature = "unicode-regex")]
pub(super) fn fold(cp: u32) -> u32 {
    match keyed_between(&FOLDS_BY_SOURCE, cp, cp) {
        [] => cp,
        [(_, target)] => *target,
        _ => unreachable!("one fold target"),
    }
}

#[cfg(not(feature = "unicode-regex"))]
pub(super) const fn fold(cp: u32) -> u32 {
    if cp >= 0x41 && cp <= 0x5A {
        cp + 32
    } else {
        cp
    }
}

#[cfg(feature = "unicode-regex")]
pub(super) fn unfold(cp: u32) -> Vec<u32> {
    let folded = fold(cp);
    let mut out = vec![cp, folded];
    out.extend(
        keyed_between(&FOLDS_BY_TARGET, folded, folded)
            .iter()
            .map(|&(_, s)| s),
    );
    out.sort_unstable();
    out.dedup();
    out
}

#[cfg(not(feature = "unicode-regex"))]
pub(super) fn unfold(cp: u32) -> Vec<u32> {
    match cp {
        0x41..=0x5A => vec![cp, cp + 32],
        0x61..=0x7A => vec![cp - 32, cp],
        _ => vec![cp],
    }
}

#[cfg(feature = "unicode-regex")]
pub(super) fn add_case_variants(set: &CodePointSet) -> CodePointSet {
    let mut targets = Vec::new();
    for i in set.intervals() {
        targets.extend(
            keyed_between(&FOLDS_BY_SOURCE, i.first, i.last)
                .iter()
                .map(|&(_, t)| t),
        );
    }
    let mut result = set.clone();
    result.add_set(&singletons(targets));
    let mut sources = Vec::new();
    for i in result.intervals() {
        sources.extend(
            keyed_between(&FOLDS_BY_TARGET, i.first, i.last)
                .iter()
                .map(|&(_, s)| s),
        );
    }
    result.add_set(&singletons(sources));
    result
}

#[cfg(not(feature = "unicode-regex"))]
pub(super) fn add_case_variants(set: &CodePointSet) -> CodePointSet {
    let mut extra = Vec::new();
    for i in set.intervals() {
        let (us, ue) = (i.first.max(0x41), i.last.min(0x5A));
        if us <= ue {
            extra.push(Interval::new(us + 32, ue + 32));
        }
        let (ls, le) = (i.first.max(0x61), i.last.min(0x7A));
        if ls <= le {
            extra.push(Interval::new(ls - 32, le - 32));
        }
    }
    let mut result = set.clone();
    if !extra.is_empty() {
        result.add_set(&CodePointSet::from_intervals(&extra));
    }
    result
}

pub(super) const fn is_word_character(cp: u32) -> bool {
    matches!(cp, 0x30..=0x39 | 0x41..=0x5A | 0x5F | 0x61..=0x7A)
}

pub(super) const fn is_word_character_ignoring_case(cp: u32) -> bool {
    is_word_character(cp) || cp == 0x017F || cp == 0x212A
}

pub(super) const fn is_line_terminator(cp: u32) -> bool {
    matches!(cp, 0x000A | 0x000D | 0x2028 | 0x2029)
}
