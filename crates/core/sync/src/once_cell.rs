use crate::{
    Notify, Signal,
    sim::{Mutation, mutated},
};
use nanocode_sys::SwapOption;
use std::{
    fmt,
    future::Future,
    sync::{
        Arc, OnceLock,
        atomic::{Ordering, fence},
    },
};

pub struct OnceCell<T> {
    value: OnceLock<T>,
    filling: SwapOption<Signal>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SetError<T> {
    AlreadyInitializedError(T),
    InitializingError(T),
}

impl<T> fmt::Display for SetError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::AlreadyInitializedError(_) => "AlreadyInitializedError",
            Self::InitializingError(_) => "InitializingError",
        })
    }
}

impl<T: fmt::Debug> std::error::Error for SetError<T> {}

impl<T> SetError<T> {
    pub const fn is_already_init_err(&self) -> bool {
        matches!(self, Self::AlreadyInitializedError(_))
    }

    pub const fn is_initializing_err(&self) -> bool {
        matches!(self, Self::InitializingError(_))
    }
}

impl<T> Default for OnceCell<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: fmt::Debug> fmt::Debug for OnceCell<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OnceCell")
            .field("value", &self.get())
            .finish()
    }
}

impl<T: Clone> Clone for OnceCell<T> {
    fn clone(&self) -> Self {
        Self::new_with(self.get().cloned())
    }
}

impl<T: PartialEq> PartialEq for OnceCell<T> {
    fn eq(&self, other: &Self) -> bool {
        self.get() == other.get()
    }
}

impl<T: Eq> Eq for OnceCell<T> {}

impl<T> From<T> for OnceCell<T> {
    fn from(value: T) -> Self {
        Self::new_with(Some(value))
    }
}

struct Filling<'cell, T> {
    cell: &'cell OnceCell<T>,
    done: Arc<Signal>,
}

impl<T> Drop for Filling<'_, T> {
    fn drop(&mut self) {
        self.cell.filling.rcu(|filling| match filling {
            Some(current) if Arc::ptr_eq(current, &self.done) => None,
            other => other.clone(),
        });
        if !mutated(Mutation::FillKeepsAbandoned) {
            self.done.fire();
        }
    }
}

impl<T> OnceCell<T> {
    #[must_use]
    pub fn new() -> Self {
        Self {
            value: OnceLock::new(),
            filling: SwapOption::empty(),
        }
    }

    #[must_use]
    pub fn new_with(value: Option<T>) -> Self {
        let cell = Self::new();
        if let Some(value) = value {
            assert!(cell.value.set(value).is_ok(), "new cell is empty");
        }
        cell
    }

    pub fn initialized(&self) -> bool {
        self.value.get().is_some()
    }

    pub fn get(&self) -> Option<&T> {
        self.value.get()
    }

    pub fn get_mut(&mut self) -> Option<&mut T> {
        self.value.get_mut()
    }

    fn claim(&self) -> Result<Filling<'_, T>, Arc<Signal>> {
        let done = Arc::new(Signal::new());
        match self
            .filling
            .rcu(|filling| filling.clone().or_else(|| Some(Arc::clone(&done))))
        {
            Some(running) => Err(running),
            None => Ok(Filling { cell: self, done }),
        }
    }

    fn fill(&self, value: T, filling: Filling<'_, T>) -> &T {
        assert!(self.value.set(value).is_ok(), "only leader fills cell");
        drop(filling);
        self.value.get().expect("cell just filled")
    }

    pub fn set(&self, value: T) -> Result<(), SetError<T>> {
        if self.initialized() {
            return Err(SetError::AlreadyInitializedError(value));
        }
        let Ok(filling) = self.claim() else {
            return Err(SetError::InitializingError(value));
        };
        if self.initialized() {
            return Err(SetError::AlreadyInitializedError(value));
        }
        self.fill(value, filling);
        Ok(())
    }

    pub async fn get_or_init<F: FnOnce() -> Fut, Fut: Future<Output = T>>(&self, init: F) -> &T {
        let Ok(value) = self
            .get_or_try_init(move || async move { Ok::<T, std::convert::Infallible>(init().await) })
            .await;
        value
    }

    pub async fn get_or_try_init<E, F: FnOnce() -> Fut, Fut: Future<Output = Result<T, E>>>(
        &self,
        init: F,
    ) -> Result<&T, E> {
        loop {
            if let Some(value) = self.get() {
                return Ok(value);
            }
            match self.claim() {
                Err(running) => running.wait().await,
                Ok(filling) => {
                    if let Some(value) = self.get() {
                        return Ok(value);
                    }
                    return Ok(self.fill(init().await?, filling));
                }
            }
        }
    }

    pub fn into_inner(self) -> Option<T> {
        self.value.into_inner()
    }

    pub fn take(&mut self) -> Option<T> {
        std::mem::take(self).into_inner()
    }
}

pub struct SetOnce<T> {
    value: OnceLock<T>,
    notify: OnceLock<Notify>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SetOnceError<T>(pub T);

impl<T> fmt::Display for SetOnceError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SetOnceError")
    }
}

impl<T: fmt::Debug> std::error::Error for SetOnceError<T> {}

impl<T> Default for SetOnce<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: fmt::Debug> fmt::Debug for SetOnce<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SetOnce")
            .field("value", &self.get())
            .finish()
    }
}

impl<T> SetOnce<T> {
    #[must_use]
    pub const fn new() -> Self {
        Self::const_new()
    }

    #[must_use]
    pub const fn const_new() -> Self {
        Self {
            value: OnceLock::new(),
            notify: OnceLock::new(),
        }
    }

    #[must_use]
    pub fn new_with(value: Option<T>) -> Self {
        let cell = Self::new();
        if let Some(value) = value {
            assert!(cell.value.set(value).is_ok(), "new cell is empty");
        }
        cell
    }

    pub fn initialized(&self) -> bool {
        self.value.get().is_some()
    }

    pub fn get(&self) -> Option<&T> {
        self.value.get()
    }

    pub fn set(&self, value: T) -> Result<(), SetOnceError<T>> {
        self.value.set(value).map_err(SetOnceError)?;
        fence(Ordering::SeqCst);
        if let Some(notify) = self.notify.get() {
            notify.notify_waiters();
        }
        Ok(())
    }

    pub fn into_inner(self) -> Option<T> {
        self.value.into_inner()
    }

    pub async fn wait(&self) -> &T {
        loop {
            if let Some(value) = self.value.get() {
                return value;
            }
            let notify = self.notify.get_or_init(Notify::new);
            let mut notified = std::pin::pin!(notify.notified());
            notified.as_mut().enable();
            fence(Ordering::SeqCst);
            if let Some(value) = self.value.get() {
                return value;
            }
            notified.await;
        }
    }
}
