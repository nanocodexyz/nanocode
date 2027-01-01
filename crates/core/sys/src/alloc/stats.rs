use core::sync::atomic::{AtomicUsize, Ordering};

static MAPPED: AtomicUsize = AtomicUsize::new(0);
static IN_PAGES: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub allocated: usize,
    pub retained: usize,
}

#[cfg(not(target_vendor = "apple"))]
pub fn stats() -> Stats {
    Stats {
        allocated: IN_PAGES.load(Ordering::Relaxed),
        retained: MAPPED.load(Ordering::Relaxed),
    }
}

pub fn mapped(bytes: usize) {
    MAPPED.fetch_add(bytes, Ordering::Relaxed);
}

pub fn unmapped(bytes: usize) {
    MAPPED.fetch_sub(bytes, Ordering::Relaxed);
}

pub fn taken(bytes: usize) {
    IN_PAGES.fetch_add(bytes, Ordering::Relaxed);
}

pub fn given(bytes: usize) {
    IN_PAGES.fetch_sub(bytes, Ordering::Relaxed);
}
