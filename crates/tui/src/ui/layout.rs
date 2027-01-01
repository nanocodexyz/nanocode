#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct Position {
    pub x: u16,
    pub y: u16,
}

impl Position {
    #[must_use]
    pub const fn new(x: u16, y: u16) -> Self {
        Self { x, y }
    }
}

impl From<(u16, u16)> for Position {
    fn from((x, y): (u16, u16)) -> Self {
        Self { x, y }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl Rect {
    pub const ZERO: Self = Self {
        x: 0,
        y: 0,
        width: 0,
        height: 0,
    };

    #[must_use]
    pub const fn new(x: u16, y: u16, width: u16, height: u16) -> Self {
        Self {
            x,
            y,
            width: x.saturating_add(width) - x,
            height: y.saturating_add(height) - y,
        }
    }

    #[must_use]
    pub const fn area(self) -> u32 {
        self.width as u32 * self.height as u32
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    #[must_use]
    pub const fn left(self) -> u16 {
        self.x
    }

    #[must_use]
    pub const fn right(self) -> u16 {
        self.x.saturating_add(self.width)
    }

    #[must_use]
    pub const fn top(self) -> u16 {
        self.y
    }

    #[must_use]
    pub const fn bottom(self) -> u16 {
        self.y.saturating_add(self.height)
    }

    #[must_use]
    pub fn intersection(self, other: Self) -> Self {
        let (left, top) = (self.x.max(other.x), self.y.max(other.y));
        Self {
            x: left,
            y: top,
            width: self.right().min(other.right()).saturating_sub(left),
            height: self.bottom().min(other.bottom()).saturating_sub(top),
        }
    }

    #[must_use]
    pub const fn contains(self, position: Position) -> bool {
        position.x >= self.x
            && position.x < self.right()
            && position.y >= self.y
            && position.y < self.bottom()
    }

    pub fn rows(self) -> impl DoubleEndedIterator<Item = Self> {
        (self.top()..self.bottom()).map(move |y| Self {
            y,
            height: 1,
            ..self
        })
    }

    #[must_use]
    pub(crate) const fn indent_x(self, offset: u16) -> Self {
        Self {
            x: self.x.saturating_add(offset),
            width: self.width.saturating_sub(offset),
            ..self
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum Alignment {
    #[default]
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Constraint {
    Min(u16),
    Length(u16),
}

pub struct Layout<const N: usize> {
    constraints: [Constraint; N],
}

fn distribute(sizes: &mut [f64], indices: &mut Vec<(usize, f64)>, mut budget: f64, floor: bool) {
    while !indices.is_empty() {
        let share = budget / indices.len() as f64;
        let mut locked = false;
        indices.retain(|&(index, bound)| {
            let fix = if floor {
                bound >= share
            } else {
                bound <= share
            };
            if fix {
                sizes[index] = bound;
                budget -= bound;
                locked = true;
            }
            !fix
        });
        if !locked {
            for &(index, _) in indices.iter() {
                sizes[index] = share;
            }
            break;
        }
    }
}

impl<const N: usize> Layout<N> {
    #[must_use]
    pub const fn vertical(constraints: [Constraint; N]) -> Self {
        Self { constraints }
    }

    #[must_use]
    pub fn areas(&self, area: Rect) -> [Rect; N] {
        let total = f64::from(area.height);
        let mut min_items = Vec::new();
        let mut len_items = Vec::new();
        let (mut mins, mut lens) = (0.0, 0.0);
        for (index, constraint) in self.constraints.into_iter().enumerate() {
            match constraint {
                Constraint::Min(size) => {
                    let s = f64::from(size);
                    mins += s;
                    min_items.push((index, s));
                }
                Constraint::Length(size) => {
                    let s = f64::from(size);
                    lens += s;
                    len_items.push((index, s));
                }
            }
        }
        let mut sizes = [0.0; N];
        if mins + lens <= total {
            for &(index, s) in &len_items {
                sizes[index] = s;
            }
            distribute(&mut sizes, &mut min_items, total - lens, true);
        } else if mins <= total {
            for &(index, s) in &min_items {
                sizes[index] = s;
            }
            distribute(&mut sizes, &mut len_items, total - mins, false);
        } else {
            distribute(&mut sizes, &mut min_items, total, false);
        }
        let mut cursor = f64::from(area.top());
        let mut prev = area.top();
        std::array::from_fn(|index| {
            cursor += sizes[index];
            let end = ((cursor * 100.0).round() / 100.0).round() as u16;
            let rect = Rect {
                x: area.x,
                y: prev,
                width: area.width,
                height: end.saturating_sub(prev),
            };
            prev = end;
            rect
        })
    }
}
