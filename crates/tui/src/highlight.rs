mod grammar;
mod highlighter;
mod parser;
mod regex;
mod syntaxes;

use crate::ui::{
    style::{Color, Style},
    text::Span,
};
use crate::unicode;
pub use grammar::{Syntax, SyntaxSet};
pub use highlighter::{FontStyle, HighlightLines, HighlightState, Theme};
pub use parser::{ParseError, ParseState};
use std::{
    path::Path,
    sync::{Once, OnceLock},
};

pub struct Assets {
    pub syntaxes: SyntaxSet,
}

pub fn assets() -> &'static Assets {
    static ASSETS: OnceLock<Assets> = OnceLock::new();
    ASSETS.get_or_init(|| Assets {
        syntaxes: SyntaxSet::load(),
    })
}

pub fn prewarm() {
    static START: Once = Once::new();
    START.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("tui-highlighting".to_owned())
            .spawn(|| _ = (assets(), theme()));
    });
}

pub fn theme() -> &'static Theme {
    static THEME: OnceLock<Theme> = OnceLock::new();
    THEME.get_or_init(|| {
        Theme::new(
            Color::Reset,
            &[
                (&["comment"], Color::DarkGray, Some(FontStyle::ITALIC)),
                (&["string"], Color::Green, None),
                (
                    &[
                        "constant.numeric",
                        "constant.language",
                        "constant.character",
                    ],
                    Color::Magenta,
                    None,
                ),
                (&["keyword", "storage"], Color::Blue, Some(FontStyle::BOLD)),
                (
                    &["entity.name.function", "support.function"],
                    Color::Cyan,
                    None,
                ),
                (
                    &[
                        "entity.name.type",
                        "entity.name.class",
                        "entity.name.struct",
                        "entity.name.enum",
                        "entity.name.trait",
                        "support.type",
                    ],
                    Color::Yellow,
                    None,
                ),
                (
                    &["variable.parameter"],
                    Color::Reset,
                    Some(FontStyle::ITALIC),
                ),
                (&["invalid"], Color::Red, Some(FontStyle::UNDERLINE)),
            ],
        )
    })
}

pub fn syntax_for_token(syntaxes: &SyntaxSet, token: &str) -> &'static Syntax {
    let tok = token.split_ascii_whitespace().next().unwrap_or_default();
    highlightable(
        syntaxes,
        syntaxes
            .find_syntax_by_token(tok)
            .or_else(|| syntaxes.find_syntax_by_extension(tok))
            .or_else(|| syntaxes.find_syntax_by_name(tok)),
    )
}

pub fn syntax_for_path(syntaxes: &SyntaxSet, path: &str) -> &'static Syntax {
    let p = Path::new(path);
    let found = [p.file_name(), p.extension()]
        .into_iter()
        .flatten()
        .filter_map(|s| s.to_str())
        .find_map(|s| syntaxes.find_syntax_by_extension(s));
    highlightable(syntaxes, found)
}

fn highlightable(syntaxes: &SyntaxSet, syntax: Option<&'static Syntax>) -> &'static Syntax {
    syntax
        .filter(|s| !matches!(s.name, "Markdown" | "MultiMarkdown"))
        .unwrap_or_else(|| syntaxes.find_syntax_plain_text())
}

pub fn line(
    highlighter: &mut HighlightLines<'_>,
    text: &str,
    syntaxes: &SyntaxSet,
) -> Vec<Span<'static>> {
    let mut start = 0;
    runs(highlighter, text, syntaxes)
        .into_iter()
        .map(|(style, end)| {
            let span = Span::styled(text[start..end].to_owned(), style);
            start = end;
            span
        })
        .collect()
}

pub(crate) fn runs(
    highlighter: &mut HighlightLines<'_>,
    text: &str,
    syntaxes: &SyntaxSet,
) -> Vec<(Style, usize)> {
    let line = format!("{text}\n");
    let Ok(regions) = highlighter.highlight_line(&line, syntaxes) else {
        return vec![(code_style(), text.len())];
    };
    let (mut out, mut end, mut prev_ok) = (Vec::<(Style, usize)>::new(), 0, false);
    for (style, region) in regions {
        let region = region.trim_end_matches('\n');
        if region.is_empty() {
            continue;
        }
        end += region.len();
        let ok = crate::text::ascii_prefix(region, false) == region.len();
        if let Some(last) = out.last_mut()
            && last.0 == style
            && prev_ok
            && ok
        {
            last.1 = end;
        } else {
            out.push((style, end));
        }
        prev_ok = ok;
    }
    if out.is_empty() {
        vec![(code_style(), 0)]
    } else {
        out
    }
}

pub fn code_style() -> Style {
    Style::default().fg(Color::Reset)
}

pub fn wrap(spans: Vec<Span<'static>>, width: u16) -> Vec<Vec<Span<'static>>> {
    wrap_spans(&spans, width)
}

pub(crate) fn wrap_spans(spans: &[Span<'_>], width: u16) -> Vec<Vec<Span<'static>>> {
    let (mut lines, mut used) = (vec![Vec::<Span<'static>>::new()], 0_u16);
    let push = |lines: &mut Vec<Vec<Span<'static>>>, text: &str, style: Style| {
        let line = lines.last_mut().expect("line");
        if let Some(last) = line.last_mut()
            && last.style == style
        {
            last.content.to_mut().push_str(text);
        } else {
            line.push(Span::styled(text.to_owned(), style));
        }
    };
    for span in spans {
        if width > 0 && crate::text::ascii_prefix(&span.content, false) == span.content.len() {
            let mut rest = span.content.as_ref();
            while !rest.is_empty() {
                if used == width {
                    lines.push(Vec::new());
                    used = 0;
                }
                let take = rest.len().min(usize::from(width - used));
                push(&mut lines, &rest[..take], span.style);
                used += take as u16;
                rest = &rest[take..];
            }
            continue;
        }
        for g in unicode::graphemes(&span.content) {
            let gw = u16::try_from(unicode::width(g)).unwrap_or(u16::MAX);
            if gw > width {
                if used > 0 {
                    lines.push(Vec::new());
                }
                push(&mut lines, "�", span.style);
                used = 1;
                continue;
            }
            if used.saturating_add(gw) > width && used > 0 {
                lines.push(Vec::new());
                used = 0;
            }
            push(&mut lines, g, span.style);
            used = used.saturating_add(gw);
        }
    }
    lines
}
