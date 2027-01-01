use std::{
    marker::PhantomData,
    pin::Pin,
    ptr,
    sync::{
        Arc,
        atomic::{AtomicPtr, Ordering},
    },
};

pub struct AtomicBox<T> {
    pointer: AtomicPtr<T>,
    owned: PhantomData<Box<T>>,
}

unsafe impl<T: Send> Sync for AtomicBox<T> {}

impl<T> Default for AtomicBox<T> {
    fn default() -> Self {
        Self::empty()
    }
}

impl<T> AtomicBox<T> {
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            pointer: AtomicPtr::new(ptr::null_mut()),
            owned: PhantomData,
        }
    }
    #[must_use]
    pub fn new(value: Option<Box<T>>) -> Self {
        Self {
            pointer: AtomicPtr::new(value.map_or(ptr::null_mut(), Box::into_raw)),
            owned: PhantomData,
        }
    }
    pub fn swap(&self, value: Option<Box<T>>) -> Option<Box<T>> {
        let raw = self.pointer.swap(
            value.map_or(ptr::null_mut(), Box::into_raw),
            Ordering::AcqRel,
        );
        (!raw.is_null()).then(|| unsafe { Box::from_raw(raw) })
    }
    pub fn take(&self) -> Option<Box<T>> {
        self.swap(None)
    }
    pub fn store(&self, value: Option<Box<T>>) {
        drop(self.swap(value));
    }
}

impl<T> Drop for AtomicBox<T> {
    fn drop(&mut self) {
        let raw = *self.pointer.get_mut();
        if !raw.is_null() {
            drop(unsafe { Box::from_raw(raw) });
        }
    }
}

pub struct AtomicPinBox<T> {
    inner: AtomicBox<T>,
}

impl<T> Default for AtomicPinBox<T> {
    fn default() -> Self {
        Self::empty()
    }
}

impl<T> AtomicPinBox<T> {
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            inner: AtomicBox::empty(),
        }
    }
    #[must_use]
    pub fn new(value: T) -> Self {
        Self {
            inner: AtomicBox::new(Some(Box::new(value))),
        }
    }
    pub fn take(&self) -> Option<Pin<Box<T>>> {
        self.inner.take().map(Box::into_pin)
    }
    pub fn store(&self, value: Option<Pin<Box<T>>>) {
        self.inner
            .store(value.map(|v| unsafe { Pin::into_inner_unchecked(v) }));
    }
}

pub struct AtomicArc<T> {
    pointer: AtomicPtr<T>,
    owned: PhantomData<Arc<T>>,
}

impl<T> Default for AtomicArc<T> {
    fn default() -> Self {
        Self::empty()
    }
}

impl<T> AtomicArc<T> {
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            pointer: AtomicPtr::new(ptr::null_mut()),
            owned: PhantomData,
        }
    }
    #[must_use]
    pub fn new(value: Option<Arc<T>>) -> Self {
        Self {
            pointer: AtomicPtr::new(arc_raw(value)),
            owned: PhantomData,
        }
    }
    pub fn swap(&self, value: Option<Arc<T>>) -> Option<Arc<T>> {
        let raw = self.pointer.swap(arc_raw(value), Ordering::AcqRel);
        (!raw.is_null()).then(|| unsafe { Arc::from_raw(raw) })
    }
    pub fn take(&self) -> Option<Arc<T>> {
        self.swap(None)
    }
    pub fn store(&self, value: Option<Arc<T>>) {
        drop(self.swap(value));
    }
}

impl<T> Drop for AtomicArc<T> {
    fn drop(&mut self) {
        let raw = *self.pointer.get_mut();
        if !raw.is_null() {
            drop(unsafe { Arc::from_raw(raw) });
        }
    }
}

fn arc_raw<T>(value: Option<Arc<T>>) -> *mut T {
    value.map_or(ptr::null_mut(), |v| Arc::into_raw(v).cast_mut())
}

pub struct AtomicStatic<T: 'static> {
    pointer: AtomicPtr<T>,
    shared: PhantomData<Option<&'static T>>,
}

impl<T: 'static> Default for AtomicStatic<T> {
    fn default() -> Self {
        Self::empty()
    }
}

impl<T: 'static> AtomicStatic<T> {
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            pointer: AtomicPtr::new(ptr::null_mut()),
            shared: PhantomData,
        }
    }
    #[must_use]
    pub fn load(&self) -> Option<&'static T> {
        unsafe { self.pointer.load(Ordering::Acquire).as_ref() }
    }
    pub fn store(&self, value: Option<&'static T>) {
        self.pointer.store(static_raw(value), Ordering::Release);
    }
    pub fn compare_exchange(
        &self,
        current: Option<&'static T>,
        new: Option<&'static T>,
    ) -> Result<Option<&'static T>, Option<&'static T>> {
        self.pointer
            .compare_exchange(
                static_raw(current),
                static_raw(new),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map(|raw| unsafe { raw.as_ref() })
            .map_err(|raw| unsafe { raw.as_ref() })
    }
}

fn static_raw<T>(value: Option<&'static T>) -> *mut T {
    value.map_or(ptr::null_mut(), |v| ptr::from_ref(v).cast_mut())
}
