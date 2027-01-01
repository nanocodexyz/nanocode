use super::{
    grammar::{ClearAmount, Scope, Syntax, SyntaxSet},
    parser::{ParseError, ParseState, ScopeStackOp},
};
use crate::ui::style::{Color, Modifier, Style};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct FontStyle(u8);

impl FontStyle {
    pub const BOLD: Self = Self(1);
    pub const UNDERLINE: Self = Self(2);
    pub const ITALIC: Self = Self(4);
}

pub struct Theme {
    foreground: Color,
    selectors: Vec<(Scope, Color, Option<FontStyle>)>,
}

impl Theme {
    pub fn new(foreground: Color, rules: &[(&[&str], Color, Option<FontStyle>)]) -> Self {
        let mut selectors: Vec<_> = rules
            .iter()
            .flat_map(|&(scopes, color, font)| {
                scopes.iter().map(move |s| (Scope::parse(s), color, font))
            })
            .collect();
        selectors.sort_by_key(|s| std::cmp::Reverse(s.0.len()));
        Self {
            foreground,
            selectors,
        }
    }

    const fn default_style(&self) -> ScoredStyle {
        ScoredStyle((-1.0, self.foreground), (-1.0, FontStyle(0)))
    }

    fn push(&self, mut style: ScoredStyle, path: &[Scope]) -> ScoredStyle {
        let last = path[path.len() - 1];
        let depth = u16::try_from(path.len() - 1).expect("scope depth");
        let weight = f64::from(3_u16.checked_mul(depth).expect("scope depth")).exp2();
        for &(scope, fg, font) in &self.selectors {
            if !scope.is_prefix_of(last) {
                continue;
            }
            let score = f64::from(scope.len()) * weight;
            if score > style.0.0 {
                style.0 = (score, fg);
            }
            if score > style.1.0
                && let Some(font) = font
            {
                style.1 = (score, font);
            }
        }
        style
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct ScoredStyle((f64, Color), (f64, FontStyle));

impl ScoredStyle {
    fn style(self) -> Style {
        let b = self.1.1.0;
        let mut m = Modifier::empty();
        for (bit, flag) in [
            (1, Modifier::BOLD),
            (2, Modifier::UNDERLINED),
            (4, Modifier::ITALIC),
        ] {
            if b & bit != 0 {
                m.insert(flag);
            }
        }
        Style::default().fg(self.0.1).add_modifier(m)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct HighlightState {
    caches: Vec<ScoredStyle>,
    scopes: Vec<Scope>,
    cleared: Vec<Vec<Scope>>,
}

impl HighlightState {
    fn push(&mut self, theme: &Theme, scope: Scope) {
        self.scopes.push(scope);
        let prev = self
            .caches
            .last()
            .copied()
            .unwrap_or_else(|| theme.default_style());
        self.caches.push(theme.push(prev, &self.scopes));
    }

    fn apply(&mut self, theme: &Theme, op: ScopeStackOp) -> bool {
        match op {
            ScopeStackOp::Push(s) => self.push(theme, s),
            ScopeStackOp::Pop(n) => {
                for _ in 0..n {
                    self.scopes.pop();
                    self.caches.pop();
                }
            }
            ScopeStackOp::Clear(amount) => {
                let cleared = match amount {
                    ClearAmount::TopN(n) => self
                        .scopes
                        .split_off(self.scopes.len().saturating_sub(n as usize)),
                    ClearAmount::All => std::mem::take(&mut self.scopes),
                };
                self.caches
                    .truncate(self.caches.len().saturating_sub(cleared.len()));
                self.cleared.push(cleared);
            }
            ScopeStackOp::Restore => {
                let Some(restored) = self.cleared.pop() else {
                    return false;
                };
                for s in restored {
                    self.push(theme, s);
                }
            }
            ScopeStackOp::Noop => {}
        }
        true
    }
}

pub struct HighlightLines<'a> {
    theme: &'a Theme,
    parse_state: ParseState,
    highlight_state: HighlightState,
}

impl<'a> HighlightLines<'a> {
    pub fn new(syntax: &Syntax, theme: &'a Theme) -> Self {
        Self {
            theme,
            parse_state: ParseState::new(syntax),
            highlight_state: HighlightState {
                caches: vec![theme.default_style()],
                scopes: Vec::new(),
                cleared: Vec::new(),
            },
        }
    }

    pub const fn from_state(
        theme: &'a Theme,
        highlight_state: HighlightState,
        parse_state: ParseState,
    ) -> Self {
        Self {
            theme,
            parse_state,
            highlight_state,
        }
    }

    pub fn state(self) -> (HighlightState, ParseState) {
        (self.highlight_state, self.parse_state)
    }

    pub fn highlight_line<'b>(
        &mut self,
        line: &'b str,
        syntaxes: &SyntaxSet,
    ) -> Result<Vec<(Style, &'b str)>, ParseError> {
        let ops = self.parse_state.parse_line(line, syntaxes)?;
        let (state, mut regions, mut pos) = (
            &mut self.highlight_state,
            Vec::with_capacity(ops.len() + 1),
            0,
        );
        for (end, op) in ops
            .into_iter()
            .chain(std::iter::once((line.len(), ScopeStackOp::Noop)))
        {
            let style = state
                .caches
                .last()
                .map_or_else(|| Style::default().fg(Color::Reset), |s| s.style());
            let text = &line[pos..end];
            if !state.apply(self.theme, op) {
                return Ok(regions);
            }
            pos = end;
            if !text.is_empty() {
                regions.push((style, text));
            }
        }
        Ok(regions)
    }
}
