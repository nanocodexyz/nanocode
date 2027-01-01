use std::ops::Range;

use crate::ui::{
    buffer::Buffer,
    layout::{Position, Rect},
    style::Modifier,
};

#[derive(Debug)]
pub(crate) struct Selection {
    region: Rect,
    anchor: Position,
    pointer: Option<Position>,
    screen: Buffer,
}

impl Selection {
    pub(crate) fn begin(regions: &[Rect], anchor: Position, screen: Buffer) -> Option<Self> {
        regions
            .iter()
            .rev()
            .copied()
            .find(|r| r.contains(anchor))
            .map(|region| Self {
                region,
                anchor,
                pointer: None,
                screen,
            })
    }

    pub(crate) fn extend(&mut self, pointer: Position) -> bool {
        let previous = self.head();
        self.pointer = Some(pointer);
        self.head() != previous
    }

    pub(crate) const fn active(&self) -> bool {
        self.pointer.is_some()
    }

    pub(crate) fn paint(&self, buffer: &mut Buffer) {
        if !self.active() {
            return;
        }
        for y in self.region.top()..self.region.bottom() {
            for x in self.region.left()..self.region.right() {
                buffer[(x, y)].clone_from(&self.screen[(x, y)]);
            }
        }
        self.highlight(buffer);
    }

    pub(crate) fn highlight(&self, buffer: &mut Buffer) {
        for (y, from, to) in self.rows() {
            for x in columns(buffer, self.region, y, from, to) {
                buffer[(x, y)].modifier.toggle(Modifier::REVERSED);
            }
        }
    }

    pub(crate) fn text(&self) -> String {
        let mut text = String::new();
        for (index, (y, from, to)) in self.rows().enumerate() {
            if index > 0 {
                text.push('\n');
            }
            let cols = columns(&self.screen, self.region, y, from, to);
            let mut x = cols.start;
            while x < cols.end {
                let cell = &self.screen[(x, y)];
                text.push_str(cell.symbol());
                x += cell.cell_width().max(1);
            }
            text.truncate(text.trim_end_matches(' ').len());
        }
        text.trim_matches('\n').to_owned()
    }

    fn head(&self) -> Option<Position> {
        let r = self.region;
        self.pointer.map(|p| {
            if p.y < r.top() {
                Position::new(r.left(), r.top())
            } else if p.y >= r.bottom() {
                Position::new(r.right() - 1, r.bottom() - 1)
            } else {
                Position::new(p.x.clamp(r.left(), r.right() - 1), p.y)
            }
        })
    }

    fn rows(&self) -> impl Iterator<Item = (u16, u16, u16)> + use<> {
        let (anchor, r) = (self.anchor, self.region);
        self.head().into_iter().flat_map(move |head| {
            let (s, e) = if (anchor.y, anchor.x) <= (head.y, head.x) {
                (anchor, head)
            } else {
                (head, anchor)
            };
            (s.y..=e.y).map(move |y| {
                (
                    y,
                    if y == s.y { s.x } else { r.left() },
                    if y == e.y { e.x } else { r.right() - 1 },
                )
            })
        })
    }
}

fn columns(buffer: &Buffer, region: Rect, y: u16, from: u16, to: u16) -> Range<u16> {
    let mut start = region.left();
    let mut x = start;
    while x <= to {
        x += buffer[(x, y)].cell_width().max(1);
        if x <= from {
            start = x;
        }
    }
    start..x.min(region.right())
}
