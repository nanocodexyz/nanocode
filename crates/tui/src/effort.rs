use std::f64::consts::{FRAC_PI_2, TAU};

use crate::input::{KeyCode, KeyEvent, KeyModifiers};
use crate::ui::{
    buffer::Buffer,
    layout::{Alignment, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};

use crate::{overlay, theme::Theme, unicode};

const DIAL_WIDTH: u16 = 17;
const DIAL_HEIGHT: u16 = 9;
const HINT: &str = "←/→ change · enter apply · esc cancel";

#[derive(Clone, Debug)]
pub struct Level {
    pub label: String,
    pub color: Color,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DialAction {
    Ignored,
    Changed,
    Selected(usize),
    Cancelled,
}

#[derive(Clone, Debug)]
pub struct EffortDial {
    title: String,
    levels: Vec<Level>,
    selected: usize,
}

impl EffortDial {
    #[must_use]
    pub fn new(title: impl Into<String>, levels: Vec<Level>, selected: usize) -> Option<Self> {
        (selected < levels.len()).then(|| Self {
            title: title.into(),
            levels,
            selected,
        })
    }

    #[must_use]
    pub const fn selected(&self) -> usize {
        self.selected
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialAction {
        let count = self.levels.len();
        match key.code {
            KeyCode::Esc => DialAction::Cancelled,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                DialAction::Cancelled
            }
            KeyCode::Enter => DialAction::Selected(self.selected),
            KeyCode::Left | KeyCode::Down | KeyCode::Char('h' | 'j') => {
                self.selected = (self.selected + count - 1) % count;
                DialAction::Changed
            }
            KeyCode::Right | KeyCode::Up | KeyCode::Tab | KeyCode::Char('l' | 'k') => {
                self.selected = (self.selected + 1) % count;
                DialAction::Changed
            }
            KeyCode::Char(d @ '1'..='9') if usize::from(d as u8 - b'1') < count => {
                self.selected = usize::from(d as u8 - b'1');
                DialAction::Changed
            }
            _ => DialAction::Ignored,
        }
    }

    pub fn render(&self, area: Rect, buffer: &mut Buffer, theme: &Theme) {
        let _span = nanocode_trace::info_span!(
            "tui.dial.render",
            width = area.width,
            height = area.height,
            levels = self.levels.len()
        )
        .entered();
        let scale_w = self
            .levels
            .iter()
            .map(|l| unicode::width(&l.label))
            .sum::<usize>()
            + 3 * self.levels.len().saturating_sub(1);
        let width = u16::try_from(
            unicode::width(HINT)
                .max(scale_w)
                .max(unicode::width(&self.title))
                + 4,
        )
        .unwrap_or(u16::MAX)
        .max(DIAL_WIDTH + 4);
        let popup = overlay::centered(area, width, DIAL_HEIGHT + 5);
        let inner = overlay::frame(popup, buffer, theme, &self.title, None);
        if inner.height < DIAL_HEIGHT || inner.width < DIAL_WIDTH {
            Paragraph::new(self.levels[self.selected].label.clone()).render(inner, buffer);
            return;
        }
        let dial_x = inner.x + (inner.width - DIAL_WIDTH) / 2;
        let level = &self.levels[self.selected];
        let fill = (self.selected + 1) as f64 / self.levels.len() as f64;
        let (rx, ry) = (
            f64::from(DIAL_WIDTH - 1) / 2.0,
            f64::from(DIAL_HEIGHT - 1) / 2.0,
        );
        let mut cells = std::collections::BTreeMap::new();
        for sample in 0..96 {
            let progress = sample as f64 / 96.0;
            let angle = progress.mul_add(TAU, -FRAC_PI_2);
            let x = rx.mul_add(angle.cos(), rx).round() as u16;
            let y = ry.mul_add(angle.sin(), ry).round() as u16;
            *cells.entry((x, y)).or_insert(false) |= progress < fill;
        }
        for ((x, y), filled) in cells {
            let (sym, color) = if filled {
                ("●", level.color)
            } else {
                ("•", theme.border())
            };
            buffer.set_string(dial_x + x, inner.y + y, sym, Style::default().fg(color));
        }
        Paragraph::new(vec![
            Line::styled(
                level.label.clone(),
                Style::default()
                    .fg(level.color)
                    .add_modifier(Modifier::BOLD),
            ),
            Line::styled(
                format!("{}/{}", self.selected + 1, self.levels.len()),
                Style::default().fg(theme.muted()),
            ),
        ])
        .alignment(Alignment::Center)
        .render(
            Rect::new(dial_x + 2, inner.y + DIAL_HEIGHT / 2 - 1, DIAL_WIDTH - 4, 2),
            buffer,
        );
        let scale: Vec<_> = self
            .levels
            .iter()
            .enumerate()
            .flat_map(|(i, l)| {
                let style = if i == self.selected {
                    Style::default().fg(l.color).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme.muted())
                };
                [
                    Span::styled(
                        if i == 0 { "" } else { " · " },
                        Style::default().fg(theme.border()),
                    ),
                    Span::styled(l.label.clone(), style),
                ]
            })
            .collect();
        Paragraph::new(vec![
            Line::default(),
            Line::from(scale),
            Line::styled(HINT, Style::default().fg(theme.muted())),
        ])
        .alignment(Alignment::Center)
        .render(
            Rect {
                y: inner.y + DIAL_HEIGHT,
                height: inner.height.saturating_sub(DIAL_HEIGHT),
                ..inner
            },
            buffer,
        );
    }
}
