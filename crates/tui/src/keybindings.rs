use crate::ui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};

use crate::{overlay, theme::Theme, unicode};

#[derive(Clone, Copy, Debug)]
pub struct Binding {
    pub keys: &'static str,
    pub action: &'static str,
}

#[derive(Clone, Copy, Debug)]
pub struct Section {
    pub title: &'static str,
    pub bindings: &'static [Binding],
}

pub fn render(
    sections: &[Section],
    selected: usize,
    area: Rect,
    buffer: &mut Buffer,
    theme: &Theme,
) {
    assert!(selected < sections.len());
    let _span = nanocode_trace::info_span!(
        "tui.help.render",
        width = area.width,
        height = area.height,
        section = sections[selected].title
    )
    .entered();
    let (keys_w, action_w) = sections
        .iter()
        .flat_map(|s| s.bindings)
        .fold((0, 0), |(k, a), b| {
            (
                k.max(unicode::width(b.keys)),
                a.max(unicode::width(b.action)),
            )
        });
    let rows = sections.iter().map(|s| s.bindings.len()).max().unwrap_or(0);
    let popup = overlay::centered(
        area,
        u16::try_from(keys_w + action_w + 7).unwrap_or(u16::MAX),
        u16::try_from(rows + 4).unwrap_or(u16::MAX),
    );
    let inner = overlay::frame(
        popup,
        buffer,
        theme,
        "Keys",
        Some("tab or ←/→ switches section · esc to close"),
    );
    let mut lines = vec![
        tabs(sections, selected, usize::from(inner.width), theme),
        Line::default(),
    ];
    lines.extend(sections[selected].bindings.iter().map(|b| {
        Line::from(vec![
            Span::styled(
                format!(" {:keys_w$}  ", b.keys),
                Style::default()
                    .fg(theme.accent())
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                unicode::ellipsize(
                    b.action,
                    usize::from(inner.width).saturating_sub(keys_w + 3),
                ),
                Style::default().fg(theme.text()),
            ),
        ])
    }));
    Paragraph::new(lines).render(inner, buffer);
}

fn tabs(sections: &[Section], selected: usize, width: usize, theme: &Theme) -> Line<'static> {
    let chosen = Style::default()
        .fg(theme.accent())
        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    let other = Style::default().fg(theme.muted());
    let total = sections
        .iter()
        .map(|s| unicode::width(s.title))
        .sum::<usize>()
        + 3 * sections.len().saturating_sub(1)
        + 1;
    if total > width {
        return Line::from(vec![
            Span::styled(format!(" {}", sections[selected].title), chosen),
            Span::styled(format!("  {}/{}", selected + 1, sections.len()), other),
        ]);
    }
    let mut spans = vec![Span::raw(" ")];
    for (i, s) in sections.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled(" · ", other));
        }
        spans.push(Span::styled(
            s.title,
            if i == selected { chosen } else { other },
        ));
    }
    Line::from(spans)
}
