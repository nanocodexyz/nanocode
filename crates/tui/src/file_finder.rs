use crate::theme::Theme;
use crate::ui::{
    style::{Modifier, Style},
    text::{Line, Span},
};

const TOP_K: usize = 256;

#[derive(Clone, Copy, Debug)]
struct Entry {
    start: u32,
    len: u32,
    name_start: u32,
}

#[derive(Clone, Debug, Default)]
pub struct FileFinder {
    files: Vec<String>,
    folder_entries: Vec<String>,
    choice_count: usize,
    query: String,
    normalized_query: String,
    arena: Vec<u8>,
    entries: Vec<Entry>,
    masks: Vec<u64>,
    matches: Vec<usize>,
    selected: usize,
    listing: bool,
}

impl FileFinder {
    #[must_use]
    pub fn new(files: Vec<String>) -> Self {
        Self::with_choices(files, Vec::new())
    }

    #[must_use]
    pub fn with_choices(mut files: Vec<String>, mut choices: Vec<String>) -> Self {
        files.sort_unstable_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
        files.dedup();
        let choice_count = choices.len();
        choices.extend(files);
        let mut arena = Vec::with_capacity(choices.iter().map(String::len).sum());
        let mut entries = Vec::with_capacity(choices.len());
        let mut masks = Vec::with_capacity(choices.len());
        for path in &choices {
            let start = u32::try_from(arena.len()).unwrap_or(u32::MAX);
            let mut mask = 0_u64;
            if path.is_ascii() {
                for &b in path.as_bytes() {
                    let lower = b.to_ascii_lowercase();
                    arena.push(lower);
                    mask |= byte_bit(lower);
                }
            } else {
                let lower = path.to_lowercase();
                for b in lower.bytes() {
                    mask |= byte_bit(b);
                }
                arena.extend_from_slice(lower.as_bytes());
            }
            let end = u32::try_from(arena.len()).unwrap_or(u32::MAX);
            let slice = &arena[start as usize..end as usize];
            let trimmed = slice.strip_suffix(b"/").unwrap_or(slice);
            let name_start = trimmed
                .iter()
                .rposition(|&b| b == b'/')
                .map_or(0, |i| u32::try_from(i + 1).unwrap_or(u32::MAX));
            entries.push(Entry {
                start,
                len: end.saturating_sub(start),
                name_start,
            });
            masks.push(mask);
        }
        let mut finder = Self {
            files: choices,
            choice_count,
            arena,
            entries,
            masks,
            ..Self::default()
        };
        finder.refresh("", false);
        finder
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.files.len()
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    #[must_use]
    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn set_query(&mut self, query: &str) {
        if self.query == query {
            return;
        }
        let normalized = if query.is_ascii() {
            query.to_ascii_lowercase()
        } else {
            query.to_lowercase()
        };
        let narrowed =
            !self.normalized_query.is_empty() && normalized.starts_with(&self.normalized_query);
        query.clone_into(&mut self.query);
        self.normalized_query = normalized;
        let q = self.normalized_query.clone();
        self.refresh(&q, narrowed);
    }

    #[must_use]
    pub const fn matches(&self) -> usize {
        self.matches.len()
    }

    #[must_use]
    pub fn selected(&self) -> Option<&str> {
        Some(self.path_at(*self.matches.get(self.selected)?))
    }

    #[must_use]
    pub fn selected_choice(&self) -> Option<usize> {
        self.matches
            .get(self.selected)
            .copied()
            .filter(|&i| i < self.choice_count)
    }

    pub const fn select_next(&mut self) {
        if !self.matches.is_empty() {
            self.selected = (self.selected + 1) % self.matches.len();
        }
    }

    pub const fn select_previous(&mut self) {
        if !self.matches.is_empty() {
            self.selected = (self.selected + self.matches.len() - 1) % self.matches.len();
        }
    }

    fn path_at(&self, index: usize) -> &str {
        if index < self.files.len() {
            &self.files[index]
        } else {
            &self.folder_entries[index - self.files.len()]
        }
    }

    fn entry_str(&self, index: usize) -> (&str, usize) {
        let e = self.entries[index];
        let start = e.start as usize;
        let text = std::str::from_utf8(&self.arena[start..start + e.len as usize]).unwrap_or("");
        (text, e.name_start as usize)
    }

    fn refresh(&mut self, query: &str, narrowed: bool) {
        let _span = nanocode_trace::info_span!(
            "tui.finder.filter",
            files = self.files.len(),
            query.bytes = self.query.len()
        )
        .entered();
        if query.is_empty() {
            self.folder_entries.clear();
            self.matches.clear();
            self.matches.extend(0..self.entries.len());
            self.selected = 0;
            self.listing = false;
            return;
        }
        if self.list_folder(query) {
            return;
        }
        let was_listing = std::mem::take(&mut self.listing);
        if was_listing {
            self.folder_entries.clear();
        }
        let qmask = query.bytes().fold(0_u64, |m, b| m | byte_bit(b));
        let mut scored = Vec::new();
        let mut eval = |index: usize| {
            if self.masks[index] & qmask != qmask {
                return;
            }
            let (path, name_start) = self.entry_str(index);
            if let Some(value) = score(path, name_start, query) {
                scored.push((std::cmp::Reverse(value), index));
            }
        };
        if narrowed && !was_listing {
            for &index in &self.matches {
                eval(index);
            }
        } else {
            for index in 0..self.masks.len() {
                eval(index);
            }
        }
        if scored.len() > TOP_K {
            scored.select_nth_unstable(TOP_K);
            scored[..TOP_K].sort_unstable();
        } else {
            scored.sort_unstable();
        }
        self.matches.clear();
        self.matches.extend(scored.into_iter().map(|(_, i)| i));
        self.selected = 0;
    }

    fn list_folder(&mut self, query: &str) -> bool {
        if !query.ends_with('/') {
            return false;
        }
        let mut direct_files = Vec::new();
        let mut subdirs = std::collections::BTreeSet::new();
        let qbytes = query.as_bytes();
        for (index, entry) in self.entries.iter().enumerate() {
            let (start, len) = (entry.start as usize, entry.len as usize);
            if len <= qbytes.len() {
                continue;
            }
            let norm = &self.arena[start..start + len];
            if !norm.starts_with(qbytes) {
                continue;
            }
            let rest = &norm[qbytes.len()..];
            if let Some(slash) = memchr::memchr(b'/', rest) {
                let prefix_len = self.query.len() + slash + 1;
                if slash > 0 && self.files[index].is_char_boundary(prefix_len) {
                    subdirs.insert(self.files[index][..prefix_len].to_owned());
                }
            } else if !rest.is_empty() {
                direct_files.push(index);
            }
        }
        if subdirs.is_empty() && direct_files.is_empty() {
            return false;
        }
        self.folder_entries.clear();
        let base = self.files.len();
        self.folder_entries.extend(subdirs);
        self.matches.clear();
        self.matches.extend(base..base + self.folder_entries.len());
        self.matches.extend(direct_files);
        self.selected = 0;
        self.listing = true;
        true
    }

    #[must_use]
    pub fn lines(&self, rows: usize, theme: &Theme) -> Vec<Line<'static>> {
        let offset = (self.selected + 1).saturating_sub(rows);
        let mut lines: Vec<_> = self
            .matches
            .iter()
            .enumerate()
            .skip(offset)
            .take(rows)
            .map(|(position, &index)| {
                let path = self.path_at(index);
                let folder = path.strip_suffix('/');
                let trimmed = folder.unwrap_or(path);
                let (dir, name) = trimmed.rsplit_once('/').unwrap_or(("", trimmed));
                let name = if folder.is_some() {
                    format!("{name}/")
                } else {
                    name.to_owned()
                };
                let selected = position == self.selected;
                let name_style = if selected {
                    Style::default()
                        .fg(theme.accent())
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme.text())
                };
                let mut spans = vec![
                    Span::styled(
                        if selected { "› " } else { "  " },
                        Style::default().fg(theme.accent()),
                    ),
                    Span::styled(name, name_style),
                ];
                if !dir.is_empty() {
                    spans.push(Span::styled(
                        format!("  {dir}/"),
                        Style::default().fg(theme.muted()),
                    ));
                }
                Line::from(spans)
            })
            .collect();
        if lines.is_empty() {
            lines.push(Line::styled(
                "  no matching files",
                Style::default().fg(theme.muted()),
            ));
        }
        lines
    }
}

#[inline]
const fn byte_bit(byte: u8) -> u64 {
    let shift = match byte {
        b'a'..=b'z' => byte - b'a',
        b'0'..=b'9' => 26 + (byte - b'0'),
        b'/' => 36,
        b'.' => 37,
        b'-' => 38,
        b'_' => 39,
        b' ' => 40,
        b':' => 41,
        b'@' => 42,
        b'+' => 43,
        b'~' => 44,
        b'$' => 45,
        0..=127 => 46 + (byte % 17),
        _ => 63,
    };
    1_u64 << shift
}

fn score(path: &str, name_start: usize, query: &str) -> Option<i64> {
    if query.is_empty() {
        return Some(0);
    }
    let bytes = path.as_bytes();
    let (mut total, mut pos, mut prev) = (0_i64, 0, None::<usize>);
    for ch in query.chars() {
        let found = if ch.is_ascii() {
            memchr::memchr(ch as u8, &bytes[pos..])?
        } else {
            path[pos..].find(ch)?
        } + pos;
        total +=
            1 + if prev == Some(found.wrapping_sub(1)) && found > 0 {
                5
            } else {
                0
            } + if found >= name_start { 3 } else { 0 }
                + if found == name_start
                    || found > 0 && matches!(bytes[found - 1], b'/' | b'_' | b'-' | b'.')
                {
                    4
                } else {
                    0
                };
        prev = Some(found);
        pos = found + ch.len_utf8();
    }
    if bytes[name_start..].starts_with(query.as_bytes()) {
        total += 20;
    }
    Some(total)
}
