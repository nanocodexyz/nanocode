use std::cmp::Ordering;

const INSERTION_THRESHOLD: usize = 24;

pub trait Sortable {
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn cmp_at(&mut self, a: usize, b: usize) -> Ordering;
    fn swap_at(&mut self, a: usize, b: usize);
}

struct SliceSort<'a, T, F> {
    slice: &'a mut [T],
    cmp: F,
}

impl<T, F: FnMut(&T, &T) -> Ordering> Sortable for SliceSort<'_, T, F> {
    fn len(&self) -> usize {
        self.slice.len()
    }

    fn cmp_at(&mut self, a: usize, b: usize) -> Ordering {
        (self.cmp)(&self.slice[a], &self.slice[b])
    }

    fn swap_at(&mut self, a: usize, b: usize) {
        self.slice.swap(a, b);
    }
}

#[inline]
pub fn insertion_by<T>(slice: &mut [T], mut cmp: impl FnMut(&T, &T) -> Ordering) {
    for i in 1..slice.len() {
        let mut j = i;
        while j > 0 && cmp(&slice[j], &slice[j - 1]) == Ordering::Less {
            slice.swap(j - 1, j);
            j -= 1;
        }
    }
}

#[inline]
pub fn sort_by<T>(slice: &mut [T], cmp: impl FnMut(&T, &T) -> Ordering) {
    if slice.len() > 1 {
        sort_stable_dyn(&mut SliceSort { slice, cmp });
    }
}

#[inline]
pub fn sort_unstable_by<T>(slice: &mut [T], cmp: impl FnMut(&T, &T) -> Ordering) {
    if slice.len() > 1 {
        sort_unstable_dyn(&mut SliceSort { slice, cmp });
    }
}

fn insertion_dyn(s: &mut dyn Sortable, len: usize) {
    for i in 1..len {
        let mut j = i;
        while j > 0 && s.cmp_at(j, j - 1) == Ordering::Less {
            s.swap_at(j - 1, j);
            j -= 1;
        }
    }
}

fn sift_down(s: &mut dyn Sortable, mut root: usize, end: usize) {
    loop {
        let mut child = root * 2 + 1;
        if child >= end {
            return;
        }
        if child + 1 < end && s.cmp_at(child, child + 1) == Ordering::Less {
            child += 1;
        }
        if s.cmp_at(root, child) == Ordering::Less {
            s.swap_at(root, child);
            root = child;
        } else {
            return;
        }
    }
}

#[inline(never)]
pub fn sort_unstable_dyn(s: &mut dyn Sortable) {
    let len = s.len();
    if len <= 1 {
        return;
    }
    if len <= INSERTION_THRESHOLD {
        insertion_dyn(s, len);
        return;
    }
    for start in (0..len / 2).rev() {
        sift_down(s, start, len);
    }
    for end in (1..len).rev() {
        s.swap_at(0, end);
        sift_down(s, 0, end);
    }
}

#[inline(never)]
pub fn sort_stable_dyn(s: &mut dyn Sortable) {
    let len = s.len();
    if len <= 1 {
        return;
    }
    if len <= INSERTION_THRESHOLD {
        insertion_dyn(s, len);
        return;
    }
    let mut order: Vec<usize> = (0..len).collect();
    let mut scratch = vec![0usize; len];
    for run in (0..len).step_by(INSERTION_THRESHOLD) {
        let end = (run + INSERTION_THRESHOLD).min(len);
        for i in (run + 1)..end {
            let key = order[i];
            let mut j = i;
            while j > run && s.cmp_at(key, order[j - 1]) == Ordering::Less {
                order[j] = order[j - 1];
                j -= 1;
            }
            order[j] = key;
        }
    }
    let mut width = INSERTION_THRESHOLD;
    while width < len {
        for left in (0..len).step_by(width * 2) {
            let mid = (left + width).min(len);
            let right = (mid + width).min(len);
            let (mut i, mut j, mut k) = (left, mid, left);
            while i < mid && j < right {
                if s.cmp_at(order[i], order[j]) != Ordering::Greater {
                    scratch[k] = order[i];
                    i += 1;
                } else {
                    scratch[k] = order[j];
                    j += 1;
                }
                k += 1;
            }
            let rem_i = mid - i;
            scratch[k..k + rem_i].copy_from_slice(&order[i..mid]);
            k += rem_i;
            scratch[k..k + (right - j)].copy_from_slice(&order[j..right]);
        }
        std::mem::swap(&mut order, &mut scratch);
        width *= 2;
    }
    for start in 0..len {
        let (mut cur, mut next) = (start, order[start]);
        if next == cur {
            continue;
        }
        order[cur] = cur;
        while next != start {
            s.swap_at(cur, next);
            cur = next;
            next = order[cur];
            order[cur] = cur;
        }
    }
}
