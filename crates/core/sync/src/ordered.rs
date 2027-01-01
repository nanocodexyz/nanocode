use std::{
    borrow::Borrow,
    cmp::Ordering,
    collections::BTreeMap,
    fmt,
    hash::{Hash, Hasher},
    ops::{Bound, Index, RangeBounds},
    sync::Arc,
};

use nanocode_sys::InlineVec;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

const NODE_ITEMS_MIN: usize = 5;
const NODE_ITEMS_MAX: usize = 16;
const NODE_ITEM_SLOTS: usize = NODE_ITEMS_MAX + 1;
const NODE_CHILD_SLOTS: usize = NODE_ITEM_SLOTS + 1;

const _: () = assert!(2 * NODE_ITEMS_MIN <= NODE_ITEMS_MAX);

type Entries<T> = InlineVec<T, NODE_ITEM_SLOTS>;
type Children<T> = InlineVec<Child<T>, NODE_CHILD_SLOTS>;
type Parts<'a, T> = (&'a mut Entries<T>, Option<&'a mut Children<T>>);

#[derive(Clone)]
struct Leaf<T> {
    entries: Entries<T>,
}

#[derive(Clone)]
struct Branch<T> {
    entries: Entries<T>,
    children: Children<T>,
}

enum Link<T> {
    Leaf(Arc<Leaf<T>>),
    Branch(Arc<Branch<T>>),
}

struct Child<T> {
    count: usize,
    node: Link<T>,
}

impl<T> Clone for Link<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Leaf(leaf) => Self::Leaf(Arc::clone(leaf)),
            Self::Branch(branch) => Self::Branch(Arc::clone(branch)),
        }
    }
}

impl<T> Clone for Child<T> {
    fn clone(&self) -> Self {
        Self {
            count: self.count,
            node: self.node.clone(),
        }
    }
}

enum Grown<T> {
    Replaced(T),
    Added,
    Split(T, Link<T>),
}

impl<T> Link<T> {
    fn entries(&self) -> &Entries<T> {
        match self {
            Self::Leaf(leaf) => &leaf.entries,
            Self::Branch(branch) => &branch.entries,
        }
    }

    fn count(&self) -> usize {
        match self {
            Self::Leaf(leaf) => leaf.entries.len(),
            Self::Branch(branch) => {
                branch.entries.len() + branch.children.iter().map(|c| c.count).sum::<usize>()
            }
        }
    }

    fn assemble(entries: Entries<T>, children: Option<Children<T>>) -> Self {
        match children {
            None => Self::Leaf(Arc::new(Leaf { entries })),
            Some(children) => Self::Branch(Arc::new(Branch { entries, children })),
        }
    }
}

impl<T: Clone> Link<T> {
    fn parts_mut(&mut self) -> Parts<'_, T> {
        match self {
            Self::Leaf(leaf) => (&mut Arc::make_mut(leaf).entries, None),
            Self::Branch(branch) => {
                let branch = Arc::make_mut(branch);
                (&mut branch.entries, Some(&mut branch.children))
            }
        }
    }

    fn insert(
        &mut self,
        item: T,
        cmp: &mut impl FnMut(&T, &T) -> Ordering,
        rightmost: bool,
    ) -> Grown<T> {
        let (entries, children) = self.parts_mut();
        let index = match entries.binary_search_by(|existing| cmp(existing, &item)) {
            Ok(index) => return Grown::Replaced(std::mem::replace(&mut entries[index], item)),
            Err(index) => index,
        };
        let children = match children {
            None => {
                entries.insert(index, item);
                None
            }
            Some(children) => {
                let last = index + 1 == children.len();
                let child = &mut children[index];
                match child.node.insert(item, cmp, rightmost && last) {
                    Grown::Replaced(old) => return Grown::Replaced(old),
                    Grown::Added => {
                        child.count += 1;
                        return Grown::Added;
                    }
                    Grown::Split(median, right) => {
                        child.count += 1;
                        let right_count = right.count();
                        children[index].count -= right_count + 1;
                        entries.insert(index, median);
                        children.insert(
                            index + 1,
                            Child {
                                count: right_count,
                                node: right,
                            },
                        );
                        Some(children)
                    }
                }
            }
        };
        if entries.len() > NODE_ITEMS_MAX {
            let at_end = index + 1 == entries.len();
            let middle = if rightmost && at_end {
                entries.len() - 2
            } else {
                entries.len() / 2
            };
            let right = entries.split_off(middle + 1);
            let median = entries.pop().expect("a full node has a median");
            let right_children = children.map(|c| c.split_off(middle + 1));
            return Grown::Split(median, Link::assemble(right, right_children));
        }
        Grown::Added
    }

    fn remove(&mut self, cmp: &mut impl FnMut(&T) -> Ordering) -> T {
        let (entries, children) = self.parts_mut();
        match (entries.binary_search_by(&mut *cmp), children) {
            (Ok(index), None) => entries.remove(index),
            (Ok(index), Some(children)) => {
                let child = &mut children[index];
                let predecessor = child.node.remove_edge(true);
                child.count -= 1;
                let old = std::mem::replace(&mut entries[index], predecessor);
                rebalance(entries, children, index);
                old
            }
            (Err(_), None) => panic!("a removed item is in the tree"),
            (Err(index), Some(children)) => {
                let child = &mut children[index];
                let old = child.node.remove(cmp);
                child.count -= 1;
                rebalance(entries, children, index);
                old
            }
        }
    }

    fn remove_edge(&mut self, last: bool) -> T {
        let (entries, children) = self.parts_mut();
        let Some(children) = children else {
            return if last {
                entries.pop().expect("a non-root node holds items")
            } else {
                entries.remove(0)
            };
        };
        let index = if last { children.len() - 1 } else { 0 };
        let child = &mut children[index];
        let item = child.node.remove_edge(last);
        child.count -= 1;
        rebalance(entries, children, index);
        item
    }
}

fn rebalance<T: Clone>(entries: &mut Entries<T>, children: &mut Children<T>, index: usize) {
    let held = children[index].node.entries().len();
    if held >= NODE_ITEMS_MIN {
        return;
    }
    let left = index
        .checked_sub(1)
        .map(|i| children[i].node.entries().len());
    let right = (index + 1 < children.len()).then(|| children[index + 1].node.entries().len());
    let lent = |lender: usize| ((lender - held) / 2).min(lender - NODE_ITEMS_MIN);
    match (left, right) {
        (Some(l), _) if l + 1 + held <= NODE_ITEMS_MAX => merge(entries, children, index - 1),
        (_, Some(r)) if held + 1 + r <= NODE_ITEMS_MAX => merge(entries, children, index),
        (Some(l), _) if l > NODE_ITEMS_MIN => shift(entries, children, index - 1, lent(l), true),
        (_, Some(r)) if r > NODE_ITEMS_MIN => shift(entries, children, index, lent(r), false),
        _ => panic!("a short node has a sibling to merge with or borrow from"),
    }
}

fn shift<T: Clone>(
    entries: &mut Entries<T>,
    children: &mut Children<T>,
    left_idx: usize,
    lent: usize,
    to_right: bool,
) {
    let separator = &mut entries[left_idx];
    let (before, after) = children.split_at_mut(left_idx + 1);
    let (left, right) = (&mut before[left_idx], &mut after[0]);
    let (left_entries, mut left_children) = left.node.parts_mut();
    let (right_entries, mut right_children) = right.node.parts_mut();
    let mut moved = 0;
    for _ in 0..lent {
        let borrowed = if to_right {
            left_entries.pop().expect("a lending sibling holds items")
        } else {
            right_entries.remove(0)
        };
        let lowered = std::mem::replace(separator, borrowed);
        if to_right {
            right_entries.insert(0, lowered);
        } else {
            left_entries.push(lowered);
        }
        moved += 1;
        if let (Some(lc), Some(rc)) = (left_children.as_deref_mut(), right_children.as_deref_mut())
        {
            let child = if to_right {
                lc.pop().expect("a lending branch holds children")
            } else {
                rc.remove(0)
            };
            moved += child.count;
            if to_right {
                rc.insert(0, child);
            } else {
                lc.push(child);
            }
        }
    }
    if to_right {
        left.count -= moved;
        right.count += moved;
    } else {
        left.count += moved;
        right.count -= moved;
    }
}

fn merge<T: Clone>(entries: &mut Entries<T>, children: &mut Children<T>, index: usize) {
    let separator = entries.remove(index);
    let right = children.remove(index + 1);
    let left = &mut children[index];
    let (left_entries, left_children) = left.node.parts_mut();
    left_entries.push(separator);
    match (right.node, left_children) {
        (Link::Leaf(leaf), None) => match Arc::try_unwrap(leaf) {
            Ok(leaf) => left_entries.append(leaf.entries),
            Err(shared) => left_entries.extend_cloned(&shared.entries),
        },
        (Link::Branch(branch), Some(left_children)) => match Arc::try_unwrap(branch) {
            Ok(branch) => {
                left_entries.append(branch.entries);
                left_children.append(branch.children);
            }
            Err(shared) => {
                left_entries.extend_cloned(&shared.entries);
                left_children.extend_cloned(&shared.children);
            }
        },
        _ => panic!("siblings sit at one height"),
    }
    left.count += 1 + right.count;
}

struct Tree<T> {
    root: Option<Link<T>>,
    count: usize,
}

impl<T> Clone for Tree<T> {
    fn clone(&self) -> Self {
        Self {
            root: self.root.clone(),
            count: self.count,
        }
    }
}

fn below<T>(entries: &Entries<T>, inclusive: bool, mut cmp: impl FnMut(&T) -> Ordering) -> usize {
    entries.partition_point(|item| match cmp(item) {
        Ordering::Less => true,
        Ordering::Equal => inclusive,
        Ordering::Greater => false,
    })
}

impl<T> Tree<T> {
    const fn new() -> Self {
        Self {
            root: None,
            count: 0,
        }
    }

    const fn len(&self) -> usize {
        self.count
    }

    fn find(&self, mut cmp: impl FnMut(&T) -> Ordering) -> Option<&T> {
        let mut link = self.root.as_ref()?;
        loop {
            match link {
                Link::Leaf(leaf) => {
                    return leaf
                        .entries
                        .binary_search_by(&mut cmp)
                        .ok()
                        .map(|i| &leaf.entries[i]);
                }
                Link::Branch(branch) => match branch.entries.binary_search_by(&mut cmp) {
                    Ok(i) => return Some(&branch.entries[i]),
                    Err(i) => link = &branch.children[i].node,
                },
            }
        }
    }

    fn edge(&self, last: bool) -> Option<&T> {
        let mut link = self.root.as_ref()?;
        loop {
            match link {
                Link::Leaf(leaf) => {
                    let i = if last { leaf.entries.len() - 1 } else { 0 };
                    return Some(&leaf.entries[i]);
                }
                Link::Branch(branch) => {
                    let i = if last { branch.children.len() - 1 } else { 0 };
                    link = &branch.children[i].node;
                }
            }
        }
    }

    fn rank_or_seek<'a>(
        &'a self,
        inclusive: bool,
        mut cmp: impl FnMut(&T) -> Ordering,
        mut cursor: Option<&mut Cursor<'a, T>>,
    ) -> usize {
        let Some(mut link) = self.root.as_ref() else {
            return 0;
        };
        let mut rank = 0;
        loop {
            match link {
                Link::Leaf(leaf) => {
                    let at = below(&leaf.entries, inclusive, &mut cmp);
                    if let Some(cursor) = cursor {
                        cursor.leaf = &leaf.entries[at..];
                    }
                    return rank + at;
                }
                Link::Branch(branch) => {
                    let at = below(&branch.entries, inclusive, &mut cmp);
                    rank += at
                        + branch
                            .children
                            .iter()
                            .take(at)
                            .map(|c| c.count)
                            .sum::<usize>();
                    if let Some(cursor) = cursor.as_deref_mut() {
                        cursor.stack.push(Frame {
                            entries: &branch.entries,
                            children: &branch.children,
                            index: at,
                        });
                    }
                    link = &branch.children[at].node;
                }
            }
        }
    }

    fn range<K, Q>(&self, range: &impl RangeBounds<Q>, project: impl Fn(&T) -> &K) -> Items<'_, T>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        let mut items = self.items(0, self.count);
        let start = match range.start_bound() {
            Bound::Unbounded => 0,
            Bound::Included(key) => self.rank_or_seek(
                false,
                |item| project(item).borrow().cmp(key),
                Some(&mut items.front),
            ),
            Bound::Excluded(key) => self.rank_or_seek(
                true,
                |item| project(item).borrow().cmp(key),
                Some(&mut items.front),
            ),
        };
        let end = match range.end_bound() {
            Bound::Unbounded => self.count,
            Bound::Included(key) => {
                self.rank_or_seek(true, |item| project(item).borrow().cmp(key), None)
            }
            Bound::Excluded(key) => {
                self.rank_or_seek(false, |item| project(item).borrow().cmp(key), None)
            }
        };
        items.start = start;
        items.end = end.max(start);
        items
    }

    const fn items(&self, start: usize, end: usize) -> Items<'_, T> {
        Items {
            root: self.root.as_ref(),
            front: Cursor::EMPTY,
            back: Cursor::EMPTY,
            start,
            end,
        }
    }
}

impl<T: Clone> Tree<T> {
    fn find_mut(&mut self, mut cmp: impl FnMut(&T) -> Ordering) -> Option<&mut T> {
        self.find(&mut cmp)?;
        let mut link = self.root.as_mut()?;
        loop {
            let (entries, children) = link.parts_mut();
            match (entries.binary_search_by(&mut cmp), children) {
                (Ok(i), _) => return Some(&mut entries[i]),
                (Err(i), Some(children)) => link = &mut children[i].node,
                (Err(_), None) => return None,
            }
        }
    }

    fn insert(&mut self, item: T, mut cmp: impl FnMut(&T, &T) -> Ordering) -> Option<T> {
        let Some(root) = self.root.as_mut() else {
            let mut entries = InlineVec::new();
            entries.push(item);
            self.root = Some(Link::Leaf(Arc::new(Leaf { entries })));
            self.count = 1;
            return None;
        };
        match root.insert(item, &mut cmp, true) {
            Grown::Replaced(old) => Some(old),
            Grown::Added => {
                self.count += 1;
                None
            }
            Grown::Split(median, right) => {
                self.count += 1;
                let root = self.root.take().expect("a split needs a root");
                let right_count = right.count();
                let mut entries = InlineVec::new();
                entries.push(median);
                let mut children = InlineVec::new();
                children.push(Child {
                    count: self.count - right_count - 1,
                    node: root,
                });
                children.push(Child {
                    count: right_count,
                    node: right,
                });
                self.root = Some(Link::Branch(Arc::new(Branch { entries, children })));
                None
            }
        }
    }

    fn shrink(&mut self, removed: T) -> T {
        let root = self.root.as_mut().expect("a removal had a root");
        let (entries, children) = root.parts_mut();
        if entries.is_empty() {
            self.root = children.and_then(InlineVec::pop).map(|c| c.node);
        }
        self.count -= 1;
        removed
    }

    fn remove(&mut self, mut cmp: impl FnMut(&T) -> Ordering) -> Option<T> {
        self.find(&mut cmp)?;
        let removed = self.root.as_mut()?.remove(&mut cmp);
        Some(self.shrink(removed))
    }

    fn pop_edge(&mut self, last: bool) -> Option<T> {
        let removed = self.root.as_mut()?.remove_edge(last);
        Some(self.shrink(removed))
    }

    fn slice(&self, start: usize, end: usize) -> Self {
        let kept = end - start;
        if self.count - kept <= kept {
            let mut tree = self.clone();
            for _ in end..self.count {
                tree.pop_edge(true);
            }
            for _ in 0..start {
                tree.pop_edge(false);
            }
            return tree;
        }
        let mut tree = Self::new();
        for item in self.items(start, end) {
            tree.insert(item.clone(), |_, _| Ordering::Less);
        }
        tree
    }

    fn into_vec(self) -> Vec<T> {
        fn drain<T: Clone>(link: Link<T>, out: &mut Vec<T>) {
            let (entries, children) = match link {
                Link::Leaf(leaf) => {
                    let entries = Arc::try_unwrap(leaf)
                        .map_or_else(|shared| shared.entries.clone(), |leaf| leaf.entries);
                    out.extend(entries);
                    return;
                }
                Link::Branch(branch) => match Arc::try_unwrap(branch) {
                    Ok(branch) => (branch.entries, branch.children),
                    Err(shared) => (shared.entries.clone(), shared.children.clone()),
                },
            };
            let mut children = children.into_iter();
            for item in entries {
                drain(children.next().expect("branch child").node, out);
                out.push(item);
            }
            drain(children.next().expect("branch last child").node, out);
        }
        let mut items = Vec::with_capacity(self.count);
        if let Some(root) = self.root {
            drain(root, &mut items);
        }
        items
    }
}

struct Frame<'a, T> {
    entries: &'a Entries<T>,
    children: &'a Children<T>,
    index: usize,
}

impl<T> Clone for Frame<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for Frame<'_, T> {}

struct Cursor<'a, T> {
    leaf: &'a [T],
    stack: Vec<Frame<'a, T>>,
}

impl<T> Clone for Cursor<'_, T> {
    fn clone(&self) -> Self {
        Self {
            leaf: self.leaf,
            stack: self.stack.clone(),
        }
    }
}

impl<'a, T> Cursor<'a, T> {
    const EMPTY: Self = Self {
        leaf: &[],
        stack: Vec::new(),
    };

    fn pop_leaf(&mut self, back: bool) -> Option<&'a T> {
        let (item, rest) = if back {
            self.leaf.split_last()?
        } else {
            self.leaf.split_first()?
        };
        self.leaf = rest;
        Some(item)
    }

    fn seek(&mut self, mut link: &'a Link<T>, mut pos: usize, back: bool) {
        'descend: loop {
            match link {
                Link::Leaf(leaf) => {
                    self.leaf = if back {
                        &leaf.entries[..=pos]
                    } else {
                        &leaf.entries[pos..]
                    };
                    return;
                }
                Link::Branch(branch) => {
                    for (i, child) in branch.children.iter().enumerate() {
                        match pos.cmp(&child.count) {
                            Ordering::Less => {
                                self.stack.push(Frame {
                                    entries: &branch.entries,
                                    children: &branch.children,
                                    index: i,
                                });
                                link = &child.node;
                                continue 'descend;
                            }
                            Ordering::Equal => {
                                self.stack.push(Frame {
                                    entries: &branch.entries,
                                    children: &branch.children,
                                    index: i + usize::from(back),
                                });
                                return;
                            }
                            Ordering::Greater => pos -= child.count + 1,
                        }
                    }
                    panic!("position beyond subtree count");
                }
            }
        }
    }

    fn descend(&mut self, mut link: &'a Link<T>, back: bool) {
        loop {
            match link {
                Link::Leaf(leaf) => {
                    self.leaf = &leaf.entries;
                    return;
                }
                Link::Branch(branch) => {
                    let i = if back { branch.children.len() - 1 } else { 0 };
                    self.stack.push(Frame {
                        entries: &branch.entries,
                        children: &branch.children,
                        index: i,
                    });
                    link = &branch.children[i].node;
                }
            }
        }
    }

    fn advance(&mut self, root: &'a Link<T>, pos: usize, back: bool) -> &'a T {
        if let Some(item) = self.pop_leaf(back) {
            return item;
        }
        if self.stack.is_empty() {
            self.seek(root, pos, back);
            if let Some(item) = self.pop_leaf(back) {
                return item;
            }
        }
        loop {
            let top = self.stack.last_mut().expect("cursor inside range");
            let frame = *top;
            if back && frame.index > 0 {
                top.index -= 1;
                self.descend(&frame.children[frame.index - 1].node, true);
                return &frame.entries[frame.index - 1];
            }
            if !back && frame.index < frame.entries.len() {
                top.index += 1;
                self.descend(&frame.children[frame.index + 1].node, false);
                return &frame.entries[frame.index];
            }
            self.stack.pop();
        }
    }
}

pub struct Items<'a, T> {
    root: Option<&'a Link<T>>,
    front: Cursor<'a, T>,
    back: Cursor<'a, T>,
    start: usize,
    end: usize,
}

impl<T> Clone for Items<'_, T> {
    fn clone(&self) -> Self {
        Self {
            root: self.root,
            front: self.front.clone(),
            back: self.back.clone(),
            start: self.start,
            end: self.end,
        }
    }
}

impl<'a, T> Iterator for Items<'a, T> {
    type Item = &'a T;

    fn next(&mut self) -> Option<&'a T> {
        if self.start >= self.end {
            return None;
        }
        let pos = self.start;
        self.start += 1;
        Some(
            self.front
                .advance(self.root.expect("non-empty range has a root"), pos, false),
        )
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.end - self.start;
        (remaining, Some(remaining))
    }
}

impl<'a, T> DoubleEndedIterator for Items<'a, T> {
    fn next_back(&mut self) -> Option<&'a T> {
        if self.start >= self.end {
            return None;
        }
        self.end -= 1;
        Some(self.back.advance(
            self.root.expect("non-empty range has a root"),
            self.end,
            true,
        ))
    }
}

impl<T> ExactSizeIterator for Items<'_, T> {}
impl<T> std::iter::FusedIterator for Items<'_, T> {}

pub struct OrdMap<K, V> {
    tree: Tree<(K, V)>,
}

impl<K, V> Clone for OrdMap<K, V> {
    fn clone(&self) -> Self {
        Self {
            tree: self.tree.clone(),
        }
    }
}

impl<K, V> Default for OrdMap<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V> OrdMap<K, V> {
    #[must_use]
    pub const fn new() -> Self {
        Self { tree: Tree::new() }
    }

    pub const fn len(&self) -> usize {
        self.tree.len()
    }

    pub const fn is_empty(&self) -> bool {
        self.tree.len() == 0
    }

    pub const fn iter(&self) -> Iter<'_, K, V> {
        Iter {
            items: self.tree.items(0, self.tree.len()),
        }
    }

    pub fn keys(&self) -> impl DoubleEndedIterator<Item = &K> + ExactSizeIterator + Clone {
        self.iter().map(|(key, _)| key)
    }

    pub fn values(&self) -> impl DoubleEndedIterator<Item = &V> + ExactSizeIterator + Clone {
        self.iter().map(|(_, value)| value)
    }

    pub fn get_min(&self) -> Option<&(K, V)> {
        self.tree.edge(false)
    }

    pub fn get_max(&self) -> Option<&(K, V)> {
        self.tree.edge(true)
    }
}

impl<K: Ord, V> OrdMap<K, V> {
    pub fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.get_key_value(key).map(|(_, value)| value)
    }

    pub fn get_key_value<Q>(&self, key: &Q) -> Option<(&K, &V)>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.tree
            .find(|entry| entry.0.borrow().cmp(key))
            .map(|(k, v)| (k, v))
    }

    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.get_key_value(key).is_some()
    }

    pub fn range<R, Q>(&self, range: R) -> Iter<'_, K, V>
    where
        R: RangeBounds<Q>,
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        Iter {
            items: self.tree.range(&range, |entry| &entry.0),
        }
    }
}

impl<K: Ord + Clone, V: Clone> OrdMap<K, V> {
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        self.tree
            .insert((key, value), |a, b| a.0.cmp(&b.0))
            .map(|(_, old)| old)
    }

    pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.remove_with_key(key).map(|(_, value)| value)
    }

    pub fn remove_with_key<Q>(&mut self, key: &Q) -> Option<(K, V)>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.tree.remove(|entry| entry.0.borrow().cmp(key))
    }

    pub fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.tree
            .find_mut(|entry| entry.0.borrow().cmp(key))
            .map(|entry| &mut entry.1)
    }

    pub const fn entry(&mut self, key: K) -> Entry<'_, K, V> {
        Entry { map: self, key }
    }

    #[must_use]
    pub fn split<Q>(&self, split: &Q) -> (Self, Self)
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        let below = self
            .tree
            .rank_or_seek(false, |e| e.0.borrow().cmp(split), None);
        let above = self
            .tree
            .rank_or_seek(true, |e| e.0.borrow().cmp(split), None);
        (
            Self {
                tree: self.tree.slice(0, below),
            },
            Self {
                tree: self.tree.slice(above, self.len()),
            },
        )
    }
}

pub struct Entry<'a, K, V> {
    map: &'a mut OrdMap<K, V>,
    key: K,
}

impl<'a, K: Ord + Clone, V: Clone> Entry<'a, K, V> {
    pub fn or_insert_with(self, value: impl FnOnce() -> V) -> &'a mut V {
        if !self.map.contains_key(&self.key) {
            self.map.insert(self.key.clone(), value());
        }
        self.map
            .get_mut(&self.key)
            .expect("an entry holds its key after insertion")
    }

    pub fn or_insert(self, value: V) -> &'a mut V {
        self.or_insert_with(|| value)
    }

    pub fn or_default(self) -> &'a mut V
    where
        V: Default,
    {
        self.or_insert_with(V::default)
    }
}

impl<K: Ord, V: PartialEq> PartialEq for OrdMap<K, V> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl<K: Ord, V: Eq> Eq for OrdMap<K, V> {}

impl<K: Ord + Hash, V: Hash> Hash for OrdMap<K, V> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        for entry in self.iter() {
            entry.hash(state);
        }
    }
}

impl<K: fmt::Debug, V: fmt::Debug> fmt::Debug for OrdMap<K, V> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_map().entries(self.iter()).finish()
    }
}

impl<K: Ord + Clone, V: Clone> Extend<(K, V)> for OrdMap<K, V> {
    fn extend<I: IntoIterator<Item = (K, V)>>(&mut self, entries: I) {
        for (key, value) in entries {
            self.insert(key, value);
        }
    }
}

impl<K: Ord + Clone, V: Clone> FromIterator<(K, V)> for OrdMap<K, V> {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(entries: I) -> Self {
        let mut map = Self::new();
        map.extend(entries);
        map
    }
}

impl<K: Ord, V, Q> Index<&Q> for OrdMap<K, V>
where
    K: Borrow<Q>,
    Q: Ord + ?Sized,
{
    type Output = V;

    fn index(&self, key: &Q) -> &V {
        self.get(key).expect("OrdMap::index: invalid key")
    }
}

impl<'a, K, V> IntoIterator for &'a OrdMap<K, V> {
    type Item = (&'a K, &'a V);
    type IntoIter = Iter<'a, K, V>;

    fn into_iter(self) -> Iter<'a, K, V> {
        self.iter()
    }
}

impl<K: Clone, V: Clone> IntoIterator for OrdMap<K, V> {
    type Item = (K, V);
    type IntoIter = std::vec::IntoIter<(K, V)>;

    fn into_iter(self) -> Self::IntoIter {
        self.tree.into_vec().into_iter()
    }
}

impl<K: Serialize, V: Serialize> Serialize for OrdMap<K, V> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.iter())
    }
}

impl<'de, K, V> Deserialize<'de> for OrdMap<K, V>
where
    K: Deserialize<'de> + Ord + Clone,
    V: Deserialize<'de> + Clone,
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        BTreeMap::<K, V>::deserialize(deserializer).map(|map| map.into_iter().collect())
    }
}

pub struct Iter<'a, K, V> {
    items: Items<'a, (K, V)>,
}

impl<K, V> Clone for Iter<'_, K, V> {
    fn clone(&self) -> Self {
        Self {
            items: self.items.clone(),
        }
    }
}

impl<'a, K, V> Iterator for Iter<'a, K, V> {
    type Item = (&'a K, &'a V);

    fn next(&mut self) -> Option<(&'a K, &'a V)> {
        self.items.next().map(|entry| (&entry.0, &entry.1))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.items.size_hint()
    }
}

impl<'a, K, V> DoubleEndedIterator for Iter<'a, K, V> {
    fn next_back(&mut self) -> Option<(&'a K, &'a V)> {
        self.items.next_back().map(|entry| (&entry.0, &entry.1))
    }
}

impl<K, V> ExactSizeIterator for Iter<'_, K, V> {}
impl<K, V> std::iter::FusedIterator for Iter<'_, K, V> {}

pub struct OrdSet<A> {
    tree: Tree<A>,
}

impl<A> Clone for OrdSet<A> {
    fn clone(&self) -> Self {
        Self {
            tree: self.tree.clone(),
        }
    }
}

impl<A> Default for OrdSet<A> {
    fn default() -> Self {
        Self::new()
    }
}

impl<A> OrdSet<A> {
    #[must_use]
    pub const fn new() -> Self {
        Self { tree: Tree::new() }
    }

    pub const fn len(&self) -> usize {
        self.tree.len()
    }

    pub const fn is_empty(&self) -> bool {
        self.tree.len() == 0
    }

    pub const fn iter(&self) -> Items<'_, A> {
        self.tree.items(0, self.tree.len())
    }

    pub fn get_min(&self) -> Option<&A> {
        self.tree.edge(false)
    }

    pub fn get_max(&self) -> Option<&A> {
        self.tree.edge(true)
    }
}

impl<A: Ord> OrdSet<A> {
    pub fn get<Q>(&self, value: &Q) -> Option<&A>
    where
        A: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.tree.find(|item| item.borrow().cmp(value))
    }

    pub fn contains<Q>(&self, value: &Q) -> bool
    where
        A: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.get(value).is_some()
    }

    pub fn range<R, Q>(&self, range: R) -> Items<'_, A>
    where
        R: RangeBounds<Q>,
        A: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.tree.range(&range, |item| item)
    }
}

impl<A: Ord + Clone> OrdSet<A> {
    pub fn insert(&mut self, value: A) -> Option<A> {
        self.tree.insert(value, Ord::cmp)
    }

    pub fn remove<Q>(&mut self, value: &Q) -> Option<A>
    where
        A: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.tree.remove(|item| item.borrow().cmp(value))
    }

    pub fn remove_min(&mut self) -> Option<A> {
        self.tree.pop_edge(false)
    }

    pub fn remove_max(&mut self) -> Option<A> {
        self.tree.pop_edge(true)
    }
}

impl<A: Ord> PartialEq for OrdSet<A> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl<A: Ord> Eq for OrdSet<A> {}

impl<A: Ord + Hash> Hash for OrdSet<A> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        for item in self.iter() {
            item.hash(state);
        }
    }
}

impl<A: fmt::Debug> fmt::Debug for OrdSet<A> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_set().entries(self.iter()).finish()
    }
}

impl<A: Ord + Clone> Extend<A> for OrdSet<A> {
    fn extend<I: IntoIterator<Item = A>>(&mut self, values: I) {
        for value in values {
            self.insert(value);
        }
    }
}

impl<A: Ord + Clone> FromIterator<A> for OrdSet<A> {
    fn from_iter<I: IntoIterator<Item = A>>(values: I) -> Self {
        let mut set = Self::new();
        set.extend(values);
        set
    }
}

impl<'a, A> IntoIterator for &'a OrdSet<A> {
    type Item = &'a A;
    type IntoIter = Items<'a, A>;

    fn into_iter(self) -> Items<'a, A> {
        self.iter()
    }
}

impl<A: Clone> IntoIterator for OrdSet<A> {
    type Item = A;
    type IntoIter = std::vec::IntoIter<A>;

    fn into_iter(self) -> Self::IntoIter {
        self.tree.into_vec().into_iter()
    }
}

impl<A: Serialize> Serialize for OrdSet<A> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter())
    }
}

impl<'de, A: Deserialize<'de> + Ord + Clone> Deserialize<'de> for OrdSet<A> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Vec::<A>::deserialize(deserializer).map(|items| items.into_iter().collect())
    }
}
