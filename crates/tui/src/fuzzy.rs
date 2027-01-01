use std::cmp::Reverse;

pub const SUGGESTION_EDITS_MAX: usize = 2;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Tier {
    Fuzzy,
    Words,
    Substring,
    Prefix,
    Exact,
}

#[derive(Clone, Copy, Debug)]
pub enum Field<'a> {
    Name(&'a str),
    Text(&'a str),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Match {
    pub tier: Tier,
    pub field: usize,
}

impl Match {
    #[must_use]
    pub const fn rank(self) -> (Reverse<Tier>, usize) {
        (Reverse(self.tier), self.field)
    }
}

#[must_use]
pub fn find(query: &str, fields: &[Field<'_>]) -> Option<Match> {
    assert!(!fields.is_empty());
    let query: Vec<_> = query.trim().chars().collect();
    if query.is_empty() {
        return Some(Match {
            tier: Tier::Exact,
            field: 0,
        });
    }
    let fields: Vec<_> = fields
        .iter()
        .map(|&f| {
            let (Field::Name(t) | Field::Text(t)) = f;
            (matches!(f, Field::Name(_)), t.chars().collect::<Vec<_>>())
        })
        .collect();
    whole(&query, &fields).or_else(|| words(&query, &fields))
}

#[must_use]
pub fn nearest<'a>(word: &str, candidates: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let word: Vec<_> = word.to_lowercase().chars().collect();
    let mut best: Option<(&str, usize)> = None;
    for candidate in candidates {
        let right: Vec<_> = candidate.to_lowercase().chars().collect();
        let d = edits(&word, &right);
        if d <= SUGGESTION_EDITS_MAX && best.is_none_or(|(_, b)| d < b) {
            best = Some((candidate, d));
        }
    }
    best.map(|(c, _)| c)
}

fn edits(left: &[char], right: &[char]) -> usize {
    let mut prev: Vec<_> = (0..=right.len()).collect();
    let mut curr = vec![0; right.len() + 1];
    for (row, &l) in left.iter().enumerate() {
        curr[0] = row + 1;
        for (col, &r) in right.iter().enumerate() {
            curr[col + 1] = (prev[col + 1] + 1)
                .min(curr[col] + 1)
                .min(prev[col] + usize::from(l != r));
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[right.len()]
}

fn whole(query: &[char], fields: &[(bool, Vec<char>)]) -> Option<Match> {
    let mut best: Option<Match> = None;
    for (field, (is_name, text)) in fields.iter().enumerate() {
        let tier = if *is_name && starts_with(text, query) {
            if text.len() == query.len() {
                Tier::Exact
            } else {
                Tier::Prefix
            }
        } else if contains(text, query) {
            Tier::Substring
        } else {
            continue;
        };
        if best.is_none_or(|b| tier > b.tier) {
            best = Some(Match { tier, field });
        }
        if tier == Tier::Exact {
            break;
        }
    }
    best
}

fn words(query: &[char], fields: &[(bool, Vec<char>)]) -> Option<Match> {
    let mut found = Match {
        tier: Tier::Words,
        field: usize::MAX,
    };
    let mut saw_word = false;
    for word in query.split(|c| c.is_whitespace()) {
        let letters: Vec<_> = word.iter().copied().filter(|&c| word_char(c)).collect();
        if letters.is_empty() {
            continue;
        }
        saw_word = true;
        let whole_query = word.len() == query.len();
        let matched = fields
            .iter()
            .position(|(is_name, text)| {
                if *is_name {
                    contains_run(text, &letters)
                } else {
                    !whole_query && contains(text, word)
                }
            })
            .map(|field| Match {
                tier: Tier::Words,
                field,
            })
            .or_else(|| {
                fields
                    .iter()
                    .position(|(is_name, text)| *is_name && word_start_subseq(text, &letters))
                    .map(|field| Match {
                        tier: Tier::Fuzzy,
                        field,
                    })
            })?;
        if matched.tier == Tier::Fuzzy {
            found.tier = Tier::Fuzzy;
        }
        found.field = found.field.min(matched.field);
    }
    saw_word.then_some(found)
}

const fn word_char(c: char) -> bool {
    !c.is_ascii() || c.is_ascii_alphanumeric()
}

fn same(a: char, b: char) -> bool {
    a == b || a.to_lowercase().eq(b.to_lowercase())
}

fn starts_with(text: &[char], prefix: &[char]) -> bool {
    text.len() >= prefix.len() && text.iter().zip(prefix).all(|(&a, &b)| same(a, b))
}

fn contains(text: &[char], needle: &[char]) -> bool {
    needle.is_empty() || text.windows(needle.len()).any(|w| starts_with(w, needle))
}

fn contains_run(text: &[char], letters: &[char]) -> bool {
    (0..text.len()).any(|start| {
        if !same(text[start], letters[0]) {
            return false;
        }
        let mut pos = start;
        for &letter in letters {
            while pos < text.len() && !word_char(text[pos]) {
                pos += 1;
            }
            if pos == text.len() || !same(text[pos], letter) {
                return false;
            }
            pos += 1;
        }
        true
    })
}

fn word_start_subseq(text: &[char], letters: &[char]) -> bool {
    let Some(anchor) = (0..text.len()).find(|&p| {
        word_char(text[p])
            && (p == 0
                || !word_char(text[p - 1])
                || text[p - 1].is_ascii_digit() != text[p].is_ascii_digit())
            && same(text[p], letters[0])
    }) else {
        return false;
    };
    let mut rest = text[anchor + 1..].iter();
    letters[1..].iter().all(|&l| rest.any(|&c| same(c, l)))
}
