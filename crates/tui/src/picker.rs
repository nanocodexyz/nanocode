use crate::input::{KeyCode, KeyEvent, KeyModifiers};
use crate::ui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};

use crate::{
    fuzzy::{self, Field},
    overlay,
    theme::Theme,
    unicode,
};

type Rank = (std::cmp::Reverse<fuzzy::Tier>, usize);
type RankedGroup = (Rank, Option<usize>, Vec<(Rank, usize)>);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ItemKind {
    Header,
    Choice,
}

#[derive(Clone, Debug)]
pub struct PickerItem {
    pub kind: ItemKind,
    pub label: String,
    pub detail: String,
    pub badge: Option<String>,
    pub current: bool,
}

impl PickerItem {
    fn new(kind: ItemKind, label: impl Into<String>) -> Self {
        Self {
            kind,
            label: label.into(),
            detail: String::new(),
            badge: None,
            current: false,
        }
    }

    #[must_use]
    pub fn header(label: impl Into<String>) -> Self {
        Self::new(ItemKind::Header, label)
    }

    #[must_use]
    pub fn choice(label: impl Into<String>) -> Self {
        Self::new(ItemKind::Choice, label)
    }

    #[must_use]
    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = detail.into();
        self
    }

    #[must_use]
    pub fn badge(mut self, badge: impl Into<String>) -> Self {
        self.badge = Some(badge.into());
        self
    }

    #[must_use]
    pub const fn current(mut self, current: bool) -> Self {
        self.current = current;
        self
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PickerAction {
    Ignored,
    Changed,
    Selected(usize),
    Cancelled,
}

fn columns(items: &[PickerItem], shown: &[usize]) -> Vec<(usize, usize)> {
    let mut widths = vec![(0, 0); shown.len()];
    let mut start = 0;
    for end in 1..=shown.len() {
        if end < shown.len() && items[shown[end]].kind != ItemKind::Header {
            continue;
        }
        let choices = shown[start..end]
            .iter()
            .map(|&i| &items[i])
            .filter(|item| item.kind == ItemKind::Choice);
        let label = choices
            .clone()
            .map(|item| unicode::width(&item.label))
            .max()
            .unwrap_or(0);
        let badge = choices
            .map(|item| item.badge.as_deref().map_or(0, unicode::width))
            .max()
            .unwrap_or(0);
        widths[start..end].fill((label, badge));
        start = end;
    }
    widths
}

fn choice_extra(item: &PickerItem, badge: usize) -> usize {
    4 + if badge == 0 { 0 } else { badge + 2 }
        + if item.detail.is_empty() {
            0
        } else {
            unicode::width(&item.detail) + 2
        }
}

#[derive(Clone, Debug)]
pub struct Picker {
    title: String,
    footer: Option<String>,
    items: Vec<PickerItem>,
    filterable: bool,
    query: String,
    visible: Vec<usize>,
    selected: Option<usize>,
    offset: usize,
}

impl Picker {
    #[must_use]
    pub fn new(title: impl Into<String>, items: Vec<PickerItem>) -> Self {
        let mut picker = Self {
            title: title.into(),
            footer: None,
            items,
            filterable: false,
            query: String::new(),
            visible: Vec::new(),
            selected: None,
            offset: 0,
        };
        picker.refilter();
        if let Some(current) = picker
            .visible
            .iter()
            .position(|&i| picker.items[i].current && picker.items[i].kind == ItemKind::Choice)
        {
            picker.selected = Some(current);
        }
        picker
    }

    #[must_use]
    pub const fn filterable(mut self) -> Self {
        self.filterable = true;
        self
    }

    #[must_use]
    pub fn footer(mut self, footer: impl Into<String>) -> Self {
        self.footer = Some(footer.into());
        self
    }

    #[must_use]
    pub fn items(&self) -> &[PickerItem] {
        &self.items
    }

    #[must_use]
    pub fn query(&self) -> &str {
        &self.query
    }

    #[must_use]
    pub fn selected(&self) -> Option<usize> {
        self.selected.map(|pos| self.visible[pos])
    }

    pub fn update_details(
        &mut self,
        mut update: impl FnMut(usize, &str) -> Option<String>,
    ) -> bool {
        let (selected, offset) = (self.selected(), self.offset);
        let mut changed = false;
        for (index, item) in self.items.iter_mut().enumerate() {
            if let Some(detail) = update(index, &item.detail)
                && detail != item.detail
            {
                item.detail = detail;
                changed = true;
            }
        }
        if changed {
            self.refilter();
            if let Some(pos) = selected.and_then(|s| self.visible.iter().position(|&i| i == s)) {
                self.selected = Some(pos);
                self.offset = offset;
            }
        }
        changed
    }

    fn refilter(&mut self) {
        let mut groups = vec![(None, Vec::new())];
        for (index, item) in self.items.iter().enumerate() {
            match item.kind {
                ItemKind::Header => groups.push((Some(index), Vec::new())),
                ItemKind::Choice => groups.last_mut().expect("initial group").1.push(index),
            }
        }
        let mut ranked: Vec<_> = groups
            .into_iter()
            .filter_map(|(header, choices)| self.ranked_group(header, choices))
            .collect();
        ranked.sort_by_key(|(best, _, _)| *best);
        self.visible = ranked
            .into_iter()
            .flat_map(|(_, header, choices)| {
                header
                    .into_iter()
                    .chain(choices.into_iter().map(|(_, i)| i))
            })
            .collect();
        self.selected = self
            .visible
            .iter()
            .position(|&i| self.items[i].kind == ItemKind::Choice);
        self.offset = 0;
    }

    fn ranked_group(&self, header: Option<usize>, choices: Vec<usize>) -> Option<RankedGroup> {
        let query = self.query.as_str();
        let grouped = header
            .filter(|_| !query.trim().is_empty())
            .and_then(|h| fuzzy::find(query, &[Field::Text(&self.items[h].label)]));
        let mut matched: Vec<_> = choices
            .into_iter()
            .filter_map(|index| {
                let item = &self.items[index];
                grouped
                    .or_else(|| {
                        fuzzy::find(
                            query,
                            &[Field::Name(&item.label), Field::Text(&item.detail)],
                        )
                    })
                    .map(|found| (found.rank(), index))
            })
            .collect();
        matched.sort_by_key(|(rank, _)| *rank);
        Some((matched.first()?.0, header, matched))
    }

    fn switch_group(&mut self, forward: bool) -> PickerAction {
        let starts: Vec<_> = (0..self.visible.len())
            .filter(|&pos| {
                self.items[self.visible[pos]].kind == ItemKind::Choice
                    && (pos == 0 || self.items[self.visible[pos - 1]].kind == ItemKind::Header)
            })
            .collect();
        if starts.len() < 2 {
            return self.step(forward, 1);
        }
        let Some(selected) = self.selected else {
            return PickerAction::Ignored;
        };
        let current = starts
            .iter()
            .rposition(|&s| s <= selected)
            .expect("first group starts at or before choice");
        let next = if forward {
            (current + 1) % starts.len()
        } else {
            (current + starts.len() - 1) % starts.len()
        };
        self.selected = Some(starts[next]);
        PickerAction::Changed
    }

    fn step(&mut self, forward: bool, count: usize) -> PickerAction {
        let Some(position) = self.selected else {
            return PickerAction::Ignored;
        };
        let choices: Vec<_> = self
            .visible
            .iter()
            .enumerate()
            .filter_map(|(pos, &i)| (self.items[i].kind == ItemKind::Choice).then_some(pos))
            .collect();
        let current = choices.iter().position(|&c| c == position).unwrap_or(0);
        let next = if forward {
            (current + count).min(choices.len() - 1)
        } else {
            current.saturating_sub(count)
        };
        self.selected = Some(choices[next]);
        PickerAction::Changed
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> PickerAction {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => PickerAction::Cancelled,
            KeyCode::Char('c') if control => PickerAction::Cancelled,
            KeyCode::Enter => self
                .selected()
                .map_or(PickerAction::Ignored, PickerAction::Selected),
            KeyCode::Up => self.step(false, 1),
            KeyCode::Down => self.step(true, 1),
            KeyCode::Tab => self.switch_group(true),
            KeyCode::BackTab => self.switch_group(false),
            KeyCode::Char('p' | 'k') if control => self.step(false, 1),
            KeyCode::Char('n' | 'j') if control => self.step(true, 1),
            KeyCode::Char('k') if !self.filterable => self.step(false, 1),
            KeyCode::Char('j') if !self.filterable => self.step(true, 1),
            KeyCode::PageUp => self.step(false, 10),
            KeyCode::PageDown => self.step(true, 10),
            KeyCode::Home => self.step(false, usize::MAX),
            KeyCode::End => self.step(true, usize::MAX),
            KeyCode::Backspace if self.filterable => {
                if self.query.pop().is_none() {
                    return PickerAction::Ignored;
                }
                self.refilter();
                PickerAction::Changed
            }
            KeyCode::Char(ch) if self.filterable && !control => {
                self.query.push(ch);
                self.refilter();
                PickerAction::Changed
            }
            _ => PickerAction::Ignored,
        }
    }

    #[must_use]
    pub fn desired_size(&self, area: Rect) -> (u16, u16) {
        let all: Vec<_> = (0..self.items.len()).collect();
        let widest = self
            .items
            .iter()
            .zip(columns(&self.items, &all))
            .map(|(item, (label, badge))| match item.kind {
                ItemKind::Header => unicode::width(&item.label),
                ItemKind::Choice => label + choice_extra(item, badge),
            })
            .max()
            .unwrap_or(0)
            .max(unicode::width(&self.title) + 4)
            .max(self.footer.as_deref().map_or(0, |f| unicode::width(f) + 4));
        let width = u16::try_from(widest + 8)
            .unwrap_or(u16::MAX)
            .min(area.width.saturating_sub(4));
        let rows = self.visible.len().max(1) + usize::from(self.filterable) + 2;
        let height = u16::try_from(rows)
            .unwrap_or(u16::MAX)
            .min(area.height.saturating_sub(2));
        (width, height)
    }

    pub fn render(&mut self, area: Rect, buffer: &mut Buffer, theme: &Theme) {
        let _span = nanocode_trace::info_span!(
            "tui.picker.render",
            width = area.width,
            height = area.height,
            items = self.items.len()
        )
        .entered();
        let (width, height) = self.desired_size(area);
        let popup = overlay::centered(area, width, height);
        let inner = overlay::frame(popup, buffer, theme, &self.title, self.footer.as_deref());
        if inner.height == 0 {
            return;
        }
        let mut lines = Vec::new();
        let mut list_height = usize::from(inner.height);
        if self.filterable {
            lines.push(Line::from(vec![
                Span::styled("filter: ", Style::default().fg(theme.muted())),
                Span::styled(self.query.clone(), Style::default().fg(theme.text())),
                Span::styled("▏", Style::default().fg(theme.accent())),
            ]));
            list_height = list_height.saturating_sub(1);
        }
        if let Some(selected) = self.selected {
            if selected < self.offset {
                self.offset = selected;
            } else if list_height > 0 && selected >= self.offset + list_height {
                self.offset = selected + 1 - list_height;
            }
        }
        if self.visible.is_empty() {
            lines.push(Line::styled(
                "  no matches",
                Style::default().fg(theme.muted()),
            ));
        }
        let mut widths = columns(&self.items, &self.visible);
        let rest = widths
            .iter()
            .zip(&self.visible)
            .filter(|&(_, &i)| self.items[i].kind == ItemKind::Choice)
            .map(|(&(_, badge), &i)| choice_extra(&self.items[i], badge))
            .max()
            .unwrap_or(0);
        if let Some(left) = usize::from(inner.width)
            .checked_sub(rest)
            .filter(|&l| l > 0)
        {
            for (label, _) in &mut widths {
                *label = (*label).min(left);
            }
        }
        for (position, &index) in self
            .visible
            .iter()
            .enumerate()
            .skip(self.offset)
            .take(list_height)
        {
            let item = &self.items[index];
            let selected = self.selected == Some(position);
            let line = match item.kind {
                ItemKind::Header => Line::styled(
                    item.label.clone(),
                    Style::default()
                        .fg(theme.muted())
                        .add_modifier(Modifier::BOLD),
                ),
                ItemKind::Choice => {
                    let label_style = if selected {
                        Style::default()
                            .fg(theme.accent())
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(theme.text())
                    };
                    let (label_w, badge_w) = widths[position];
                    let label = unicode::ellipsize(&item.label, label_w);
                    let mut spans = vec![
                        Span::styled(
                            if selected { "› " } else { "  " },
                            Style::default().fg(theme.accent()),
                        ),
                        Span::styled(label.clone(), label_style),
                        Span::styled(
                            if item.current { " ✓" } else { "  " },
                            Style::default().fg(theme.accent()),
                        ),
                        Span::raw(" ".repeat(label_w - unicode::width(&label))),
                    ];
                    if badge_w > 0 {
                        let badge = item.badge.as_deref().unwrap_or_default();
                        let pad = " ".repeat(badge_w - unicode::width(badge));
                        spans.push(Span::styled(
                            format!("  {badge}{pad}"),
                            Style::default().fg(theme.thinking_high()),
                        ));
                    }
                    if !item.detail.is_empty() {
                        spans.push(Span::styled(
                            format!("  {}", item.detail),
                            Style::default().fg(theme.muted()),
                        ));
                    }
                    Line::from(spans)
                }
            };
            lines.push(line);
        }
        Paragraph::new(lines).render(inner, buffer);
    }
}
