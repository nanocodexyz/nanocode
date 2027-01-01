use std::cmp::{max, min};

pub(super) const CODE_POINT_MAX: u32 = 0x10_FFFF;
pub(super) const ASCII_LAST: u32 = 0x7F;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Interval {
    pub(super) first: u32,
    pub(super) last: u32,
}

impl Interval {
    pub(super) const fn new(first: u32, last: u32) -> Self {
        Self { first, last }
    }
}

#[derive(Debug)]
pub(super) struct Class {
    invert: bool,
    ascii: u128,
    wide: Box<[Interval]>,
}

impl Class {
    pub(super) fn new(invert: bool, set: &CodePointSet) -> Self {
        let wide_start = set.intervals.partition_point(|i| i.last <= ASCII_LAST);
        let wide = set.intervals[wide_start..]
            .iter()
            .map(|i| Interval::new(i.first.max(ASCII_LAST + 1), i.last))
            .collect();
        Self {
            invert,
            ascii: set.ascii_mask(),
            wide,
        }
    }

    pub(super) fn contains(&self, cp: u32) -> bool {
        let contained = if cp <= ASCII_LAST {
            self.ascii & (1 << cp) != 0
        } else {
            let idx = self.wide.partition_point(|i| i.last < cp);
            self.wide.get(idx).is_some_and(|i| i.first <= cp)
        };
        contained != self.invert
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct CodePointSet {
    intervals: Vec<Interval>,
}

impl CodePointSet {
    pub(super) const fn new() -> Self {
        Self {
            intervals: Vec::new(),
        }
    }

    pub(super) fn from_intervals(intervals: &[Interval]) -> Self {
        let mut set = Self::new();
        for &interval in intervals {
            set.add(interval);
        }
        set
    }

    #[cfg(feature = "unicode-regex")]
    pub(super) fn from_sorted(intervals: Vec<Interval>) -> Self {
        for pair in intervals.windows(2) {
            assert!(pair[0].last + 1 < pair[1].first);
        }
        Self { intervals }
    }

    pub(super) fn intervals(&self) -> &[Interval] {
        &self.intervals
    }

    pub(super) fn add_one(&mut self, cp: u32) {
        self.add(Interval::new(cp, cp));
    }

    pub(super) fn add(&mut self, interval: Interval) {
        assert!(interval.first <= interval.last && interval.last <= CODE_POINT_MAX);
        let start = self
            .intervals
            .partition_point(|e| e.last + 1 < interval.first);
        let end = self
            .intervals
            .partition_point(|e| e.first <= interval.last + 1);
        if start == end {
            self.intervals.insert(start, interval);
            return;
        }
        let merged = Interval::new(
            min(interval.first, self.intervals[start].first),
            max(interval.last, self.intervals[end - 1].last),
        );
        self.intervals.splice(start..end, [merged]);
    }

    pub(super) fn add_set(&mut self, other: &Self) {
        let (left, right) = (&self.intervals, &other.intervals);
        let mut merged: Vec<Interval> = Vec::with_capacity(left.len() + right.len());
        let (mut l, mut r) = (0, 0);
        while l < left.len() || r < right.len() {
            let interval =
                if r == right.len() || (l < left.len() && left[l].first <= right[r].first) {
                    l += 1;
                    left[l - 1]
                } else {
                    r += 1;
                    right[r - 1]
                };
            match merged.last_mut() {
                Some(last) if interval.first <= last.last + 1 => {
                    last.last = last.last.max(interval.last);
                }
                _ => merged.push(interval),
            }
        }
        self.intervals = merged;
    }

    pub(super) fn ascii_mask(&self) -> u128 {
        let mut mask = 0;
        for interval in &self.intervals {
            for cp in interval.first..=interval.last.min(ASCII_LAST) {
                mask |= 1 << cp;
            }
        }
        mask
    }

    pub(super) fn inverted(&self) -> Self {
        let mut intervals = Vec::with_capacity(self.intervals.len() + 1);
        let mut next = 0;
        for interval in &self.intervals {
            if interval.first > next {
                intervals.push(Interval::new(next, interval.first - 1));
            }
            next = interval.last + 1;
        }
        if next <= CODE_POINT_MAX {
            intervals.push(Interval::new(next, CODE_POINT_MAX));
        }
        Self { intervals }
    }
}
