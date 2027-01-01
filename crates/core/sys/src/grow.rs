use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicUsize, Ordering};

pub struct Grow {
    data: Box<[UnsafeCell<MaybeUninit<u8>>]>,
    claimed: AtomicUsize,
    written: AtomicUsize,
}

unsafe impl Sync for Grow {}

impl Grow {
    #[must_use]
    pub fn with_capacity(bytes: &[u8], capacity: usize) -> Self {
        let capacity = capacity.max(bytes.len());
        let mut data: Vec<UnsafeCell<MaybeUninit<u8>>> = Vec::with_capacity(capacity);
        unsafe {
            data.set_len(capacity);
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                data.as_mut_ptr().cast::<u8>(),
                bytes.len(),
            );
        }
        Self {
            data: data.into_boxed_slice(),
            claimed: AtomicUsize::new(bytes.len()),
            written: AtomicUsize::new(bytes.len()),
        }
    }

    pub fn as_slice(&self) -> &[u8] {
        let written = self.written.load(Ordering::Acquire);
        unsafe {
            std::slice::from_raw_parts(
                UnsafeCell::raw_get(self.data.as_ptr()).cast::<u8>(),
                written,
            )
        }
    }

    pub fn append(&self, at: usize, more: &[u8]) -> bool {
        let Some(end) = at.checked_add(more.len()) else {
            return false;
        };
        if end > self.data.len()
            || self
                .claimed
                .compare_exchange(at, end, Ordering::AcqRel, Ordering::Relaxed)
                .is_err()
        {
            return false;
        }
        unsafe {
            std::ptr::copy_nonoverlapping(
                more.as_ptr(),
                UnsafeCell::raw_get(self.data.as_ptr().add(at)).cast::<u8>(),
                more.len(),
            );
        }
        self.written.store(end, Ordering::Release);
        true
    }
}
