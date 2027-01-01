use crate::ui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use crate::{format::sanitize_terminal_text_inline, theme::Theme, unicode};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QueueKind {
    Steer,
    FollowUp,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QueueState {
    Pending,
    Sent,
    Failed,
}

#[derive(Clone, Debug)]
pub struct QueuedPrompt {
    pub id: String,
    pub kind: QueueKind,
    pub state: QueueState,
    pub text: String,
}

#[derive(Clone, Debug, Default)]
pub struct Queue {
    items: Vec<QueuedPrompt>,
    selected: Option<usize>,
}

impl Queue {
    #[must_use]
    pub fn items(&self) -> &[QueuedPrompt] {
        &self.items
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.items.len()
    }

    pub fn push(&mut self, item: QueuedPrompt) {
        self.items.push(item);
    }

    pub fn set_state(&mut self, id: &str, state: QueueState) -> bool {
        self.items.iter_mut().find(|i| i.id == id).is_some_and(|i| {
            i.state = state;
            true
        })
    }

    pub fn remove(&mut self, id: &str) -> Option<QueuedPrompt> {
        let i = self.items.iter().position(|item| item.id == id)?;
        let removed = self.items.remove(i);
        self.clamp_selection();
        Some(removed)
    }

    pub fn remove_first(&mut self, kind: QueueKind) -> Option<QueuedPrompt> {
        let i = self.items.iter().position(|item| item.kind == kind)?;
        let removed = self.items.remove(i);
        self.clamp_selection();
        Some(removed)
    }

    pub fn drain_kind(&mut self, kind: QueueKind) -> Vec<QueuedPrompt> {
        let (drained, kept) = std::mem::take(&mut self.items)
            .into_iter()
            .partition(|i| i.kind == kind);
        self.items = kept;
        self.clamp_selection();
        drained
    }

    pub fn convert(&mut self, id: &str, kind: QueueKind) -> bool {
        self.items.iter_mut().find(|i| i.id == id).is_some_and(|i| {
            i.kind = kind;
            i.state = QueueState::Pending;
            true
        })
    }

    #[must_use]
    pub fn selected(&self) -> Option<&QueuedPrompt> {
        self.selected.and_then(|i| self.items.get(i))
    }

    pub const fn select_previous(&mut self) -> bool {
        if self.items.is_empty() {
            return false;
        }
        self.selected = Some(match self.selected {
            None => self.items.len() - 1,
            Some(i) => i.saturating_sub(1),
        });
        true
    }

    pub const fn select_next(&mut self) -> bool {
        let Some(i) = self.selected else { return false };
        self.selected = if i + 1 < self.items.len() {
            Some(i + 1)
        } else {
            None
        };
        true
    }

    pub const fn clear_selection(&mut self) {
        self.selected = None;
    }

    fn clamp_selection(&mut self) {
        self.selected = self
            .selected
            .and_then(|i| self.items.len().checked_sub(1).map(|m| i.min(m)));
    }

    #[must_use]
    pub fn lines(&self, width: u16, theme: &Theme) -> Vec<Line<'static>> {
        let _span = nanocode_trace::info_span!("tui.queue.layout", width, items = self.items.len())
            .entered();
        self.items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let (label, color) = match (item.kind, item.state) {
                    (_, QueueState::Failed) => ("failed", theme.thinking_max()),
                    (QueueKind::Steer, QueueState::Sent) => ("steering", theme.accent()),
                    (QueueKind::Steer, QueueState::Pending) => ("steer", theme.accent()),
                    (QueueKind::FollowUp, _) => ("queued", theme.muted()),
                };
                let (mark, st) = if self.selected == Some(i) {
                    (
                        "› ",
                        Style::default()
                            .fg(theme.text())
                            .add_modifier(Modifier::BOLD),
                    )
                } else {
                    ("↳ ", Style::default().fg(theme.muted()))
                };
                let pre = format!("{mark}{label}: ");
                let avail = usize::from(width).saturating_sub(unicode::width(&pre));
                let txt = unicode::ellipsize(&sanitize_terminal_text_inline(&item.text), avail);
                Line::from(vec![
                    Span::styled(pre, Style::default().fg(color)),
                    Span::styled(txt, st),
                ])
            })
            .collect()
    }
}
