use super::highlight::{HighlightLines, SyntaxSet, Theme as SyntaxTheme};
use crate::markdown::truncate_graphemes;
use crate::theme::Theme;
use crate::ui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use crate::unicode;

pub fn render(source: &str, width: u16, theme: &Theme) -> Vec<Line<'static>> {
    render_rows(source, width, theme, usize::MAX).0
}

pub fn render_rows(
    source: &str,
    width: u16,
    theme: &Theme,
    rows: usize,
) -> (Vec<Line<'static>>, usize) {
    let _span =
        nanocode_trace::info_span!("tui.diff.render", width, text.bytes = source.len()).entered();
    if width == 0 {
        return (Vec::new(), 0);
    }
    let syntax_theme = super::highlight::theme();
    let mut rendered = Rows {
        lines: Vec::new(),
        limit: rows,
        total: 0,
    };
    for file in parse(source) {
        if rendered.total > 0 {
            rendered.push(Line::default());
        }
        render_file(&mut rendered, &file, width, theme, syntax_theme);
    }
    (rendered.lines, rendered.total)
}

struct Rows {
    lines: Vec<Line<'static>>,
    limit: usize,
    total: usize,
}

impl Rows {
    fn push(&mut self, line: Line<'static>) {
        if self.lines.len() < self.limit {
            self.lines.push(line);
        }
        self.total += 1;
    }

    const fn full(&self) -> bool {
        self.lines.len() >= self.limit
    }
}

struct FileDiff {
    path: String,
    hunks: Vec<Hunk>,
}

struct Hunk {
    heading: String,
    lines: Vec<DiffLine>,
    next_old: Option<u64>,
    next_new: Option<u64>,
    relative_lines: bool,
}

impl Default for Hunk {
    fn default() -> Self {
        Self {
            heading: String::new(),
            lines: Vec::new(),
            next_old: Some(1),
            next_new: Some(1),
            relative_lines: true,
        }
    }
}

pub struct DiffLine {
    pub kind: DiffLineKind,
    pub text: String,
    pub old_line: Option<u64>,
    pub new_line: Option<u64>,
}

#[derive(Clone, Copy)]
pub enum DiffLineKind {
    Context,
    Addition,
    Deletion,
}

fn parse(source: &str) -> Vec<FileDiff> {
    let mut files = Vec::<FileDiff>::new();
    let mut current_file = None;
    let mut current_hunk = None;
    let mut old_path = None;
    let mut apply_patch = false;
    let push_file = |files: &mut Vec<FileDiff>, path: String| {
        files.push(FileDiff {
            path,
            hunks: Vec::new(),
        });
        files.len() - 1
    };

    for line in source.trim_end_matches('\n').lines() {
        if line == "*** Begin Patch" {
            apply_patch = true;
            continue;
        }
        if matches!(line, "*** End Patch" | "*** End of File") {
            continue;
        }
        let header_path = line
            .strip_prefix("diff --git ")
            .and_then(|p| p.split_ascii_whitespace().nth(1))
            .and_then(clean_path)
            .or_else(|| {
                let p = [
                    "*** Add File: ",
                    "*** Update File: ",
                    "*** Delete File: ",
                    "*** Move to: ",
                ]
                .into_iter()
                .find_map(|prefix| line.strip_prefix(prefix))?;
                apply_patch = true;
                Some(p.to_owned())
            });
        if let Some(path) = header_path {
            current_file = Some(push_file(&mut files, path));
            current_hunk = None;
            old_path = None;
            continue;
        }
        if !apply_patch && let Some(path) = line.strip_prefix("--- ") {
            if current_file.is_some_and(|f| !files[f].hunks.is_empty()) {
                (current_file, current_hunk) = (None, None);
            }
            old_path = clean_path(path);
            continue;
        }
        if !apply_patch && let Some(path) = line.strip_prefix("+++ ") {
            if current_file.is_none()
                && let Some(path) = clean_path(path).or_else(|| old_path.take())
            {
                current_file = Some(push_file(&mut files, path));
            }
            continue;
        }
        if line.starts_with("@@") {
            let file =
                *current_file.get_or_insert_with(|| push_file(&mut files, "diff".to_owned()));
            let body = line.trim_start_matches('@').trim();
            let (ranges, context) = body
                .split_once("@@")
                .map_or((body, ""), |(r, c)| (r.trim(), c.trim()));
            let mut tokens = ranges.split_ascii_whitespace();
            let old_tok = tokens.next();
            let new_tok = tokens.next();
            let parse_start = |tok: Option<&str>, prefix: char| {
                tok?.strip_prefix(prefix)?.split(',').next()?.parse().ok()
            };
            let (old_start, new_start) = (parse_start(old_tok, '-'), parse_start(new_tok, '+'));
            let relative_lines = old_start.is_none() && new_start.is_none();
            let heading = match (
                old_tok.filter(|t| t.starts_with('-')),
                new_tok.filter(|t| t.starts_with('+')),
                context.is_empty(),
            ) {
                (Some(o), Some(n), true) => format!("{o} → {n}"),
                (Some(o), Some(n), false) => format!("{o} → {n} · {context}"),
                _ if !body.is_empty() => body.to_owned(),
                _ => String::new(),
            };
            files[file].hunks.push(Hunk {
                heading,
                lines: Vec::new(),
                next_old: old_start.or(relative_lines.then_some(1)),
                next_new: new_start.or(relative_lines.then_some(1)),
                relative_lines,
            });
            current_hunk = Some(files[file].hunks.len() - 1);
            continue;
        }
        if [
            "index ",
            "new file mode ",
            "deleted file mode ",
            "old mode ",
            "new mode ",
            "similarity index ",
            "dissimilarity index ",
            "rename from ",
            "rename to ",
            "copy from ",
            "copy to ",
            "Binary files ",
        ]
        .into_iter()
        .any(|p| line.starts_with(p))
            || line.starts_with("\\ No newline at end of file")
        {
            continue;
        }
        let (kind, text) = if let Some(rest) = line.strip_prefix('+') {
            (DiffLineKind::Addition, rest)
        } else if let Some(rest) = line.strip_prefix('-') {
            (DiffLineKind::Deletion, rest)
        } else if let Some(rest) = line.strip_prefix(' ') {
            (DiffLineKind::Context, rest)
        } else {
            (DiffLineKind::Context, line)
        };
        let file = *current_file.get_or_insert_with(|| push_file(&mut files, "diff".to_owned()));
        let hunk_idx = *current_hunk.get_or_insert_with(|| {
            files[file].hunks.push(Hunk::default());
            files[file].hunks.len() - 1
        });
        let hunk = &mut files[file].hunks[hunk_idx];
        let old_line = if matches!(kind, DiffLineKind::Addition) {
            None
        } else {
            let n = hunk.next_old;
            hunk.next_old = n.map(|v| v.saturating_add(1));
            n
        };
        let new_line = if matches!(kind, DiffLineKind::Deletion) {
            None
        } else {
            let n = hunk.next_new;
            hunk.next_new = n.map(|v| v.saturating_add(1));
            n
        };
        hunk.lines.push(DiffLine {
            kind,
            text: text.to_owned(),
            old_line,
            new_line,
        });
    }

    if files.is_empty() {
        files.push(FileDiff {
            path: "diff".to_owned(),
            hunks: vec![Hunk::default()],
        });
    }
    files.retain(|f| !f.hunks.is_empty());
    files
}

fn clean_path(path: &str) -> Option<String> {
    let path = path.trim().split_ascii_whitespace().next()?;
    (path != "/dev/null").then(|| {
        path.strip_prefix("a/")
            .or_else(|| path.strip_prefix("b/"))
            .unwrap_or(path)
            .to_owned()
    })
}

fn render_file(
    rendered: &mut Rows,
    file: &FileDiff,
    width: u16,
    theme: &Theme,
    syntax_theme: &SyntaxTheme,
) {
    let (add, del) = change_counts(file.hunks.iter().flat_map(|h| &h.lines));
    let counts = format!(" · +{add} −{del}");
    let num_w = file
        .hunks
        .iter()
        .flat_map(|h| &h.lines)
        .flat_map(|l| [l.old_line, l.new_line])
        .flatten()
        .map(|n| n.to_string().len())
        .max()
        .and_then(|w| u16::try_from(w).ok())
        .unwrap_or(1);
    let overhead = num_w.saturating_mul(2).saturating_add(9);
    if width <= overhead {
        let label = keep_tail(&file.path, &counts, width, true);
        render_narrow_file(rendered, &label, file, width, theme);
        return;
    }

    let label = keep_tail(&file.path, &counts, width.saturating_sub(5), true);
    rendered.push(component_header(&label, width, theme));
    let assets = super::highlight::assets();
    let syntax = super::highlight::syntax_for_path(&assets.syntaxes, &file.path);
    let code_width = width.saturating_sub(overhead).max(1);
    for hunk in &file.hunks {
        rendered.push(hunk_divider(
            &hunk_label(hunk, width.saturating_sub(5)),
            width,
            theme,
        ));
        let mut old_hl = HighlightLines::new(syntax, syntax_theme);
        let mut new_hl = HighlightLines::new(syntax, syntax_theme);
        for line in &hunk.lines {
            if rendered.full() {
                rendered.total +=
                    super::highlight::wrap_spans(&[Span::raw(line.text.as_str())], code_width)
                        .len();
                continue;
            }
            let spans = highlighted_diff_line(line, &mut old_hl, &mut new_hl, &assets.syntaxes);
            for (index, code) in super::highlight::wrap(spans, code_width)
                .into_iter()
                .enumerate()
            {
                rendered.push(component_body(line, code, index, num_w, code_width, theme));
            }
        }
    }
    rendered.push(Line::from(Span::styled(
        format!("╰{}╯", "─".repeat(usize::from(width.saturating_sub(2)))),
        Style::default().fg(theme.border()),
    )));
}

fn render_narrow_file(
    rendered: &mut Rows,
    label: &str,
    file: &FileDiff,
    width: u16,
    theme: &Theme,
) {
    rendered.push(Line::from(Span::styled(
        truncate_graphemes(label, width),
        Style::default()
            .fg(theme.accent())
            .add_modifier(Modifier::BOLD),
    )));
    let code_width = width.saturating_sub(1);
    for hunk in &file.hunks {
        rendered.push(Line::from(Span::styled(
            hunk_label(hunk, width),
            Style::default().fg(theme.muted()),
        )));
        for line in &hunk.lines {
            if rendered.full() {
                rendered.total += if code_width == 0 {
                    1
                } else {
                    hard_wrap(&line.text, code_width).len()
                };
                continue;
            }
            if code_width == 0 {
                rendered.push(Line::from(Span::styled(
                    &marker(line.kind)[..1],
                    marker_style(line.kind, theme),
                )));
                continue;
            }
            for text in hard_wrap(&line.text, code_width) {
                rendered.push(Line::from(vec![
                    Span::styled(&marker(line.kind)[..1], marker_style(line.kind, theme)),
                    Span::styled(text, super::highlight::code_style()),
                ]));
            }
        }
    }
}

fn hunk_label(hunk: &Hunk, width: u16) -> String {
    let (add, del) = change_counts(hunk.lines.iter());
    let heading = if hunk.heading.is_empty() {
        "changes"
    } else {
        &hunk.heading
    };
    let pos = if hunk.relative_lines {
        " · relative lines"
    } else {
        ""
    };
    keep_tail(
        &format!("{heading}{pos}"),
        &format!(" · +{add} −{del}"),
        width,
        false,
    )
}

fn keep_tail(head: &str, tail: &str, width: u16, clip_start: bool) -> String {
    let w = usize::from(width);
    let tail_w = unicode::width(tail);
    if unicode::width(head) + tail_w <= w {
        return format!("{head}{tail}");
    }
    let Some(room) = w.checked_sub(tail_w) else {
        return truncate_graphemes(&format!("{head}{tail}"), width);
    };
    let head = if clip_start {
        unicode::ellipsize_start(head, room)
    } else {
        unicode::ellipsize(head, room)
    };
    format!("{head}{tail}")
}

fn change_counts<'a>(lines: impl Iterator<Item = &'a DiffLine>) -> (usize, usize) {
    lines.fold((0, 0), |(add, del), line| match line.kind {
        DiffLineKind::Addition => (add + 1, del),
        DiffLineKind::Deletion => (add, del + 1),
        DiffLineKind::Context => (add, del),
    })
}

fn framed_rule(
    left: &'static str,
    right: &'static str,
    label: &str,
    label_style: Style,
    width: u16,
    theme: &Theme,
) -> Line<'static> {
    let label = truncate_graphemes(label, width.saturating_sub(5));
    let label_w = u16::try_from(unicode::width(&label)).unwrap_or(u16::MAX);
    let fill = width.saturating_sub(label_w.saturating_add(5));
    let border = Style::default().fg(theme.border());
    Line::from(vec![
        Span::styled(left, border),
        Span::styled(label, label_style),
        Span::styled(format!(" {}{right}", "─".repeat(usize::from(fill))), border),
    ])
}

pub fn component_header(label: &str, width: u16, theme: &Theme) -> Line<'static> {
    framed_rule(
        "╭─ ",
        "╮",
        label,
        Style::default()
            .fg(theme.accent())
            .add_modifier(Modifier::BOLD),
        width,
        theme,
    )
}

pub fn hunk_divider(label: &str, width: u16, theme: &Theme) -> Line<'static> {
    framed_rule(
        "├─ ",
        "┤",
        label,
        Style::default().fg(theme.muted()),
        width,
        theme,
    )
}

pub fn component_body(
    line: &DiffLine,
    code: Vec<Span<'static>>,
    wrap_index: usize,
    line_number_width: u16,
    code_width: u16,
    theme: &Theme,
) -> Line<'static> {
    let used: usize = code.iter().map(Span::width).sum();
    let padding = usize::from(code_width).saturating_sub(used);
    let border = Style::default().fg(theme.border());
    let w = usize::from(line_number_width);
    let gutter = if wrap_index > 0 {
        format!(" {:w$} {:w$} ", "", "")
    } else {
        let old = line.old_line.map_or_else(String::new, |n| n.to_string());
        let new = line.new_line.map_or_else(String::new, |n| n.to_string());
        format!(" {old:>w$} {new:>w$} ")
    };
    let mut spans = Vec::with_capacity(code.len() + 7);
    spans.push(Span::styled("│", border));
    spans.push(Span::styled(gutter, Style::default().fg(theme.muted())));
    spans.push(Span::styled("│", border));
    spans.push(if wrap_index == 0 {
        Span::styled(marker(line.kind), marker_style(line.kind, theme))
    } else {
        Span::styled("↪ ", Style::default().fg(theme.muted()))
    });
    spans.extend(code);
    spans.push(Span::styled(
        " ".repeat(padding),
        super::highlight::code_style(),
    ));
    spans.push(Span::styled(" │", border));
    Line::from(spans)
}

const fn marker(kind: DiffLineKind) -> &'static str {
    match kind {
        DiffLineKind::Context => "  ",
        DiffLineKind::Addition => "+ ",
        DiffLineKind::Deletion => "- ",
    }
}

fn marker_style(kind: DiffLineKind, theme: &Theme) -> Style {
    let color = match kind {
        DiffLineKind::Context => theme.muted(),
        DiffLineKind::Addition => Color::Green,
        DiffLineKind::Deletion => Color::Red,
    };
    Style::default().fg(color).add_modifier(Modifier::BOLD)
}

pub fn highlighted_diff_line(
    line: &DiffLine,
    old: &mut HighlightLines<'_>,
    new: &mut HighlightLines<'_>,
    syntaxes: &SyntaxSet,
) -> Vec<Span<'static>> {
    match line.kind {
        DiffLineKind::Context => {
            super::highlight::runs(new, &line.text, syntaxes);
            super::highlight::line(old, &line.text, syntaxes)
        }
        DiffLineKind::Addition => super::highlight::line(new, &line.text, syntaxes),
        DiffLineKind::Deletion => super::highlight::line(old, &line.text, syntaxes),
    }
}

fn hard_wrap(text: &str, width: u16) -> Vec<String> {
    super::highlight::wrap(vec![Span::raw(text.to_owned())], width)
        .into_iter()
        .map(|line| line.into_iter().map(|s| s.content).collect())
        .collect()
}
