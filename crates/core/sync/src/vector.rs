use std::{
    fmt,
    hash::{Hash, Hasher},
    ops::{Index, IndexMut},
    sync::Arc,
};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

const LEAF_ITEMS: usize = 16;
const BRANCH_CHILDREN: usize = 32;
const LEAF_BITS: u32 = LEAF_ITEMS.trailing_zeros();
const LEAF_MASK: usize = LEAF_ITEMS - 1;
const BRANCH_BITS: u32 = BRANCH_CHILDREN.trailing_zeros();
const BRANCH_MASK: usize = BRANCH_CHILDREN - 1;

#[derive(Clone)]
struct Leaf<A> {
    slots: [Option<A>; LEAF_ITEMS],
}

impl<A> Leaf<A> {
    const fn new() -> Self {
        Self {
            slots: [const { None }; LEAF_ITEMS],
        }
    }

    const fn item(&self, index: usize) -> &A {
        self.slots[index]
            .as_ref()
            .expect("a live slot holds an item")
    }

    const fn item_mut(&mut self, index: usize) -> &mut A {
        self.slots[index]
            .as_mut()
            .expect("a live slot holds an item")
    }

    fn take(&mut self, index: usize) -> A {
        self.slots[index].take().expect("a live slot holds an item")
    }
}

enum Link<A> {
    Leaf(Arc<Leaf<A>>),
    Branch(Arc<Branch<A>>),
}

impl<A> Clone for Link<A> {
    fn clone(&self) -> Self {
        match self {
            Self::Leaf(leaf) => Self::Leaf(Arc::clone(leaf)),
            Self::Branch(branch) => Self::Branch(Arc::clone(branch)),
        }
    }
}

struct Branch<A> {
    children: [Option<Link<A>>; BRANCH_CHILDREN],
}

impl<A> Clone for Branch<A> {
    fn clone(&self) -> Self {
        Self {
            children: self.children.clone(),
        }
    }
}

impl<A> Branch<A> {
    const fn new() -> Self {
        Self {
            children: [const { None }; BRANCH_CHILDREN],
        }
    }
}

const fn child_index(position: usize, level: usize) -> usize {
    (position >> (BRANCH_BITS as usize * level)) & BRANCH_MASK
}

const fn span(height: usize) -> usize {
    1 << (BRANCH_BITS as usize * height)
}

struct Spine<A> {
    root: Option<Link<A>>,
    height: usize,
    start: usize,
    count: usize,
}

impl<A> Clone for Spine<A> {
    fn clone(&self) -> Self {
        Self {
            root: self.root.clone(),
            height: self.height,
            start: self.start,
            count: self.count,
        }
    }
}

impl<A> Spine<A> {
    const fn new() -> Self {
        Self {
            root: None,
            height: 0,
            start: 0,
            count: 0,
        }
    }

    fn leaf(&self, index: usize) -> &Leaf<A> {
        let position = self.start + index;
        let mut link = self.root.as_ref().expect("non-empty spine");
        for level in (0..self.height).rev() {
            let Link::Branch(branch) = link else {
                panic!("branch expected");
            };
            link = branch.children[child_index(position, level)]
                .as_ref()
                .expect("live child");
        }
        let Link::Leaf(leaf) = link else {
            panic!("leaf expected");
        };
        leaf
    }
}

impl<A: Clone> Spine<A> {
    fn leaf_mut(&mut self, index: usize) -> &mut Leaf<A> {
        let position = self.start + index;
        let mut link = self.root.as_mut().expect("non-empty spine");
        for level in (0..self.height).rev() {
            let Link::Branch(branch) = link else {
                panic!("branch expected");
            };
            link = Arc::make_mut(branch).children[child_index(position, level)]
                .as_mut()
                .expect("live child");
        }
        let Link::Leaf(leaf) = link else {
            panic!("leaf expected");
        };
        Arc::make_mut(leaf)
    }

    fn push_last(&mut self, leaf: Arc<Leaf<A>>) {
        let Some(root) = self.root.take() else {
            self.root = Some(Link::Leaf(leaf));
            self.height = 0;
            self.start = 0;
            self.count = 1;
            return;
        };
        let position = self.start + self.count;
        let root = if position == span(self.height) {
            let mut branch = Branch::new();
            branch.children[0] = Some(root);
            self.height += 1;
            Link::Branch(Arc::new(branch))
        } else {
            root
        };
        let mut link = self.root.insert(root);
        for level in (1..self.height).rev() {
            let Link::Branch(branch) = link else {
                panic!("branch expected");
            };
            link = Arc::make_mut(branch).children[child_index(position, level)]
                .get_or_insert_with(|| Link::Branch(Arc::new(Branch::new())));
        }
        let Link::Branch(branch) = link else {
            panic!("branch expected");
        };
        Arc::make_mut(branch).children[child_index(position, 0)] = Some(Link::Leaf(leaf));
        self.count += 1;
    }

    fn take(
        link: &mut Link<A>,
        level: usize,
        position: usize,
        live: (usize, usize),
    ) -> Arc<Leaf<A>> {
        let Link::Branch(branch) = link else {
            panic!("branch expected");
        };
        let slot = &mut Arc::make_mut(branch).children[child_index(position, level)];
        if level == 0 {
            let Some(Link::Leaf(leaf)) = slot.take() else {
                panic!("live leaf expected");
            };
            return leaf;
        }
        let leaf = Self::take(
            slot.as_mut().expect("live child"),
            level - 1,
            position,
            live,
        );
        let shift = BRANCH_BITS as usize * level;
        let first = position >> shift << shift;
        if live.1 <= first || first + (1 << shift) <= live.0 {
            *slot = None;
        }
        leaf
    }

    fn pop_edge(&mut self, back: bool) -> Arc<Leaf<A>> {
        let (pos, live) = if back {
            let last = self.start + self.count - 1;
            (last, (self.start, last))
        } else {
            (self.start, (self.start + 1, self.start + self.count))
        };
        let leaf = if self.height == 0 {
            let Some(Link::Leaf(leaf)) = self.root.take() else {
                panic!("single leaf expected");
            };
            leaf
        } else {
            Self::take(
                self.root.as_mut().expect("non-empty spine"),
                self.height - 1,
                pos,
                live,
            )
        };
        if !back {
            self.start += 1;
        }
        self.count -= 1;
        if self.count == 0 {
            self.root = None;
            self.height = 0;
            self.start = 0;
            return leaf;
        }
        while self.height > 0 {
            let child_span = span(self.height - 1);
            let Some(Link::Branch(root)) = self.root.as_mut() else {
                panic!("branch root expected");
            };
            let consumed = self.start / child_span;
            if consumed > 0 {
                Arc::make_mut(root).children.rotate_left(consumed);
                self.start -= consumed * child_span;
            }
            if self.start + self.count > child_span {
                break;
            }
            let first = root.children[0].clone().expect("live first child");
            self.root = Some(first);
            self.height -= 1;
        }
        leaf
    }
}

struct Part<A> {
    leaf: Arc<Leaf<A>>,
    start: usize,
    end: usize,
}

impl<A> Clone for Part<A> {
    fn clone(&self) -> Self {
        Self {
            leaf: Arc::clone(&self.leaf),
            start: self.start,
            end: self.end,
        }
    }
}

impl<A> Part<A> {
    const fn len(&self) -> usize {
        self.end - self.start
    }

    const fn whole(leaf: Arc<Leaf<A>>) -> Self {
        Self {
            leaf,
            start: 0,
            end: LEAF_ITEMS,
        }
    }

    fn single(value: A) -> Self {
        let mut leaf = Leaf::new();
        leaf.slots[0] = Some(value);
        Self {
            leaf: Arc::new(leaf),
            start: 0,
            end: 1,
        }
    }
}

impl<A: Clone> Part<A> {
    fn push(&mut self, value: A) {
        Arc::make_mut(&mut self.leaf).slots[self.end] = Some(value);
        self.end += 1;
    }

    fn take_edge(part: &mut Option<Self>, back: bool) -> A {
        let this = part.as_mut().expect("non-empty part");
        let index = if back { this.end - 1 } else { this.start };
        let value = if this.len() == 1 {
            match Arc::get_mut(&mut this.leaf) {
                Some(leaf) => leaf.take(index),
                None => this.leaf.item(index).clone(),
            }
        } else {
            Arc::make_mut(&mut this.leaf).take(index)
        };
        if back {
            this.end -= 1;
        } else {
            this.start += 1;
        }
        if this.start == this.end {
            *part = None;
        }
        value
    }

    fn drop_edge(part: &mut Option<Self>, count: usize, back: bool) {
        let this = part.as_mut().expect("part for drop");
        if count == this.len() {
            *part = None;
            return;
        }
        let leaf = Arc::make_mut(&mut this.leaf);
        let range = if back {
            this.end - count..this.end
        } else {
            this.start..this.start + count
        };
        for index in range {
            leaf.take(index);
        }
        if back {
            this.end -= count;
        } else {
            this.start += count;
        }
    }

    fn drain(self, out: &mut Vec<A>) {
        match Arc::try_unwrap(self.leaf) {
            Ok(mut leaf) => out.extend((self.start..self.end).map(|i| leaf.take(i))),
            Err(shared) => out.extend((self.start..self.end).map(|i| shared.item(i).clone())),
        }
    }
}

pub struct Vector<A> {
    head: Option<Part<A>>,
    middle: Spine<A>,
    tail: Option<Part<A>>,
    len: usize,
}

impl<A> Clone for Vector<A> {
    fn clone(&self) -> Self {
        Self {
            head: self.head.clone(),
            middle: self.middle.clone(),
            tail: self.tail.clone(),
            len: self.len,
        }
    }
}

impl<A> Default for Vector<A> {
    fn default() -> Self {
        Self::new()
    }
}

enum Segment {
    Head(usize),
    Middle(usize),
    Tail(usize),
}

impl<A> Vector<A> {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            head: None,
            middle: Spine::new(),
            tail: None,
            len: 0,
        }
    }

    pub const fn len(&self) -> usize {
        self.len
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    const fn segment(&self, index: usize) -> Segment {
        let head_len = match &self.head {
            Some(head) => head.len(),
            None => 0,
        };
        if index < head_len {
            return Segment::Head(index);
        }
        let index = index - head_len;
        let middle_items = self.middle.count << LEAF_BITS;
        if index < middle_items {
            Segment::Middle(index)
        } else {
            Segment::Tail(index - middle_items)
        }
    }

    fn run(&self, index: usize, back: bool) -> &[Option<A>] {
        let (slots, start, end, at) = match self.segment(index) {
            Segment::Head(offset) => {
                let head = self.head.as_ref().expect("head");
                (&head.leaf.slots, head.start, head.end, head.start + offset)
            }
            Segment::Middle(offset) => (
                &self.middle.leaf(offset >> LEAF_BITS).slots,
                0,
                LEAF_ITEMS,
                offset & LEAF_MASK,
            ),
            Segment::Tail(offset) => {
                let tail = self.tail.as_ref().expect("tail");
                (&tail.leaf.slots, tail.start, tail.end, tail.start + offset)
            }
        };
        if back {
            &slots[start..=at]
        } else {
            &slots[at..end]
        }
    }

    pub const fn iter(&self) -> Iter<'_, A> {
        Iter {
            vector: self,
            front: &[],
            back: &[],
            start: 0,
            end: self.len,
        }
    }

    pub fn get(&self, index: usize) -> Option<&A> {
        if index >= self.len {
            return None;
        }
        Some(match self.segment(index) {
            Segment::Head(offset) => {
                let head = self.head.as_ref().expect("head");
                head.leaf.item(head.start + offset)
            }
            Segment::Middle(offset) => self
                .middle
                .leaf(offset >> LEAF_BITS)
                .item(offset & LEAF_MASK),
            Segment::Tail(offset) => {
                let tail = self.tail.as_ref().expect("tail");
                tail.leaf.item(tail.start + offset)
            }
        })
    }

    pub fn front(&self) -> Option<&A> {
        self.get(0)
    }

    pub fn back(&self) -> Option<&A> {
        self.get(self.len.checked_sub(1)?)
    }

    pub fn last(&self) -> Option<&A> {
        self.back()
    }

    pub fn clear(&mut self) {
        *self = Self::new();
    }
}

impl<A: Clone> Vector<A> {
    #[must_use]
    pub fn skip(&self, count: usize) -> Self {
        if count >= self.len {
            return Self::new();
        }
        let mut vector = self.clone();
        vector.drop_edge(count, false);
        vector
    }

    #[must_use]
    pub fn take(&self, count: usize) -> Self {
        assert!(count <= self.len, "Vector::take: count beyond the length");
        let mut vector = self.clone();
        vector.drop_edge(self.len - count, true);
        vector
    }

    fn drop_edge(&mut self, count: usize, back: bool) {
        let mut left = count;
        while left > 0 {
            let near = if back { &mut self.tail } else { &mut self.head };
            if let Some(part) = near.as_ref() {
                let dropped = left.min(part.len());
                Part::drop_edge(near, dropped, back);
                left -= dropped;
            } else if self.middle.count > 0 {
                let leaf = self.middle.pop_edge(back);
                if left >= LEAF_ITEMS {
                    left -= LEAF_ITEMS;
                } else {
                    *near = Some(Part::whole(leaf));
                }
            } else {
                let far = if back { &mut self.head } else { &mut self.tail };
                let dropped = left.min(far.as_ref().expect("far part").len());
                Part::drop_edge(far, dropped, back);
                left -= dropped;
            }
        }
        self.len -= count;
    }

    pub fn push_back(&mut self, value: A) {
        self.len += 1;
        match &mut self.tail {
            Some(tail) if tail.end < LEAF_ITEMS => {
                tail.push(value);
                return;
            }
            Some(_) => {
                let full = self.tail.take().expect("full tail");
                if self.head.is_none() && self.middle.count == 0 {
                    self.head = Some(full);
                } else {
                    self.middle.push_last(full.leaf);
                }
            }
            None => {
                if let Some(head) = &mut self.head
                    && self.middle.count == 0
                    && head.end < LEAF_ITEMS
                {
                    head.push(value);
                    return;
                }
            }
        }
        self.tail = Some(Part::single(value));
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&A) -> bool) {
        let mut kept = Self::new();
        for item in self.iter() {
            if keep(item) {
                kept.push_back(item.clone());
            }
        }
        if kept.len < self.len {
            *self = kept;
        }
    }

    pub fn get_mut(&mut self, index: usize) -> Option<&mut A> {
        if index >= self.len {
            return None;
        }
        Some(match self.segment(index) {
            Segment::Head(offset) => {
                let head = self.head.as_mut().expect("head");
                Arc::make_mut(&mut head.leaf).item_mut(head.start + offset)
            }
            Segment::Middle(offset) => self
                .middle
                .leaf_mut(offset >> LEAF_BITS)
                .item_mut(offset & LEAF_MASK),
            Segment::Tail(offset) => {
                let tail = self.tail.as_mut().expect("tail");
                Arc::make_mut(&mut tail.leaf).item_mut(tail.start + offset)
            }
        })
    }

    fn pop_edge(&mut self, back: bool) -> Option<A> {
        if self.len == 0 {
            return None;
        }
        let near = if back { &mut self.tail } else { &mut self.head };
        if near.is_none() && self.middle.count > 0 {
            *near = Some(Part::whole(self.middle.pop_edge(back)));
        }
        let value = if near.is_some() {
            Part::take_edge(near, back)
        } else {
            let far = if back { &mut self.head } else { &mut self.tail };
            Part::take_edge(far, back)
        };
        self.len -= 1;
        Some(value)
    }

    pub fn pop_front(&mut self) -> Option<A> {
        self.pop_edge(false)
    }

    pub fn pop_back(&mut self) -> Option<A> {
        self.pop_edge(true)
    }
}

pub struct Iter<'a, A> {
    vector: &'a Vector<A>,
    front: &'a [Option<A>],
    back: &'a [Option<A>],
    start: usize,
    end: usize,
}

impl<A> Clone for Iter<'_, A> {
    fn clone(&self) -> Self {
        Self {
            vector: self.vector,
            front: self.front,
            back: self.back,
            start: self.start,
            end: self.end,
        }
    }
}

impl<'a, A> Iterator for Iter<'a, A> {
    type Item = &'a A;

    fn next(&mut self) -> Option<&'a A> {
        if self.start >= self.end {
            return None;
        }
        if self.front.is_empty() {
            self.front = self.vector.run(self.start, false);
        }
        let (first, rest) = self.front.split_first().expect("run holds item");
        self.front = rest;
        self.start += 1;
        Some(first.as_ref().expect("live slot"))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.end - self.start;
        (remaining, Some(remaining))
    }
}

impl<'a, A> DoubleEndedIterator for Iter<'a, A> {
    fn next_back(&mut self) -> Option<&'a A> {
        if self.start >= self.end {
            return None;
        }
        if self.back.is_empty() {
            self.back = self.vector.run(self.end - 1, true);
        }
        let (last, rest) = self.back.split_last().expect("run holds item");
        self.back = rest;
        self.end -= 1;
        Some(last.as_ref().expect("live slot"))
    }
}

impl<A> ExactSizeIterator for Iter<'_, A> {}
impl<A> std::iter::FusedIterator for Iter<'_, A> {}

impl<A: PartialEq> PartialEq for Vector<A> {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.iter().eq(other.iter())
    }
}

impl<A: Eq> Eq for Vector<A> {}

impl<A: Hash> Hash for Vector<A> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        for item in self.iter() {
            item.hash(state);
        }
    }
}

impl<A: fmt::Debug> fmt::Debug for Vector<A> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_list().entries(self.iter()).finish()
    }
}

impl<A: Clone> Extend<A> for Vector<A> {
    fn extend<I: IntoIterator<Item = A>>(&mut self, values: I) {
        for value in values {
            self.push_back(value);
        }
    }
}

impl<A: Clone> FromIterator<A> for Vector<A> {
    fn from_iter<I: IntoIterator<Item = A>>(values: I) -> Self {
        let mut vector = Self::new();
        vector.extend(values);
        vector
    }
}

impl<A> Index<usize> for Vector<A> {
    type Output = A;

    fn index(&self, index: usize) -> &A {
        self.get(index).unwrap_or_else(|| {
            panic!(
                "Vector::index: index out of bounds: {index} >= {}",
                self.len
            )
        })
    }
}

impl<A: Clone> IndexMut<usize> for Vector<A> {
    fn index_mut(&mut self, index: usize) -> &mut A {
        let len = self.len;
        self.get_mut(index)
            .unwrap_or_else(|| panic!("Vector::index_mut: index out of bounds: {index} >= {len}"))
    }
}

impl<'a, A> IntoIterator for &'a Vector<A> {
    type Item = &'a A;
    type IntoIter = Iter<'a, A>;

    fn into_iter(self) -> Iter<'a, A> {
        self.iter()
    }
}

impl<A: Clone> IntoIterator for Vector<A> {
    type Item = A;
    type IntoIter = std::vec::IntoIter<A>;

    fn into_iter(mut self) -> Self::IntoIter {
        let mut items = Vec::with_capacity(self.len);
        if let Some(head) = self.head.take() {
            head.drain(&mut items);
        }
        for _ in 0..self.middle.count {
            Part::whole(self.middle.pop_edge(false)).drain(&mut items);
        }
        if let Some(tail) = self.tail.take() {
            tail.drain(&mut items);
        }
        items.into_iter()
    }
}

impl<A: Serialize> Serialize for Vector<A> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter())
    }
}

impl<'de, A: Deserialize<'de> + Clone> Deserialize<'de> for Vector<A> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Vec::<A>::deserialize(deserializer).map(|items| items.into_iter().collect())
    }
}
