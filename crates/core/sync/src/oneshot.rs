use nanocode_sys::{AtomicBox, AtomicWaker};
use std::{
    fmt,
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    task::{Context, Poll},
};

const VALUE_SENT: u8 = 0b001;
const RECEIVER_CLOSED: u8 = 0b010;
const SENDER_DROPPED: u8 = 0b100;

pub mod error {
    use std::fmt;

    #[derive(Debug, Eq, PartialEq, Clone)]
    pub struct RecvError(pub(super) ());

    impl fmt::Display for RecvError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("channel closed")
        }
    }

    impl std::error::Error for RecvError {}

    #[derive(Debug, Eq, PartialEq, Clone)]
    pub enum TryRecvError {
        Empty,
        Closed,
    }

    impl fmt::Display for TryRecvError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(match self {
                Self::Empty => "channel empty",
                Self::Closed => "channel closed",
            })
        }
    }

    impl std::error::Error for TryRecvError {}
}

use error::{RecvError, TryRecvError};

struct Inner<T> {
    state: AtomicU8,
    value: AtomicBox<T>,
    receiver: AtomicWaker,
    sender: AtomicWaker,
}

pub struct Sender<T> {
    inner: Option<Arc<Inner<T>>>,
}

pub struct Receiver<T> {
    inner: Option<Arc<Inner<T>>>,
    closed: Closed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Closed {
    Open,
    WithValue,
    Empty,
}

#[must_use]
pub fn channel<T>() -> (Sender<T>, Receiver<T>) {
    let inner = Arc::new(Inner {
        state: AtomicU8::new(0),
        value: AtomicBox::empty(),
        receiver: AtomicWaker::new(),
        sender: AtomicWaker::new(),
    });
    (
        Sender {
            inner: Some(Arc::clone(&inner)),
        },
        Receiver {
            inner: Some(inner),
            closed: Closed::Open,
        },
    )
}

impl<T> fmt::Debug for Sender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sender").finish_non_exhaustive()
    }
}

impl<T> fmt::Debug for Receiver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Receiver").finish_non_exhaustive()
    }
}

impl<T> Sender<T> {
    pub fn send(mut self, value: T) -> Result<(), T> {
        let inner = self.inner.take().expect("sender holds channel until send");
        if inner.state.load(Ordering::Acquire) & RECEIVER_CLOSED != 0 {
            return Err(value);
        }
        inner.value.store(Some(Box::new(value)));
        if inner.state.fetch_or(VALUE_SENT, Ordering::AcqRel) & RECEIVER_CLOSED != 0 {
            return Err(*inner.value.take().expect("closed before value taken"));
        }
        inner.receiver.wake_by_ref();
        Ok(())
    }

    fn inner(&self) -> &Inner<T> {
        self.inner.as_ref().expect("sender holds channel")
    }

    pub fn is_closed(&self) -> bool {
        self.inner().state.load(Ordering::Acquire) & RECEIVER_CLOSED != 0
    }

    pub fn poll_closed(&mut self, context: &mut Context<'_>) -> Poll<()> {
        if self.is_closed() {
            return Poll::Ready(());
        }
        self.inner().sender.register(context.waker());
        if self.is_closed() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }

    pub async fn closed(&mut self) {
        std::future::poll_fn(|cx| self.poll_closed(cx)).await;
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take()
            && inner.state.fetch_or(SENDER_DROPPED, Ordering::AcqRel) & RECEIVER_CLOSED == 0
        {
            inner.receiver.wake_by_ref();
        }
    }
}

impl<T> Receiver<T> {
    fn ready(&self, inner: &Inner<T>) -> Option<Result<T, RecvError>> {
        if self.closed == Closed::Empty {
            return Some(Err(RecvError(())));
        }
        let state = inner.state.load(Ordering::Acquire);
        if state & VALUE_SENT != 0 {
            return Some(Ok(*inner.value.take().expect("sent value present")));
        }
        (state & SENDER_DROPPED != 0).then_some(Err(RecvError(())))
    }

    pub fn try_recv(&mut self) -> Result<T, TryRecvError> {
        let Some(inner) = self.inner.as_ref() else {
            return Err(TryRecvError::Closed);
        };
        let Some(outcome) = self.ready(inner) else {
            return Err(TryRecvError::Empty);
        };
        self.inner = None;
        outcome.map_err(|_| TryRecvError::Closed)
    }

    pub fn close(&mut self) {
        let Some(inner) = self.inner.as_ref() else {
            return;
        };
        let previous = inner.state.fetch_or(RECEIVER_CLOSED, Ordering::AcqRel);
        if self.closed == Closed::Open {
            self.closed = if previous & VALUE_SENT != 0 {
                Closed::WithValue
            } else {
                Closed::Empty
            };
        }
        if previous & (VALUE_SENT | SENDER_DROPPED) == 0 {
            inner.sender.wake_by_ref();
        }
    }

    pub const fn is_terminated(&self) -> bool {
        self.inner.is_none()
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn blocking_recv(self) -> Result<T, RecvError> {
        crate::block_on(self)
    }
}

impl<T> Future for Receiver<T> {
    type Output = Result<T, RecvError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let inner = Arc::clone(this.inner.as_ref().expect("called after complete"));
        if let Some(outcome) = this.ready(&inner) {
            this.inner = None;
            return Poll::Ready(outcome);
        }
        inner.receiver.register(context.waker());
        if let Some(outcome) = this.ready(&inner) {
            this.inner = None;
            Poll::Ready(outcome)
        } else {
            Poll::Pending
        }
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            let previous = inner.state.fetch_or(RECEIVER_CLOSED, Ordering::AcqRel);
            if previous & (VALUE_SENT | SENDER_DROPPED) == 0 {
                inner.sender.wake_by_ref();
            }
            if previous & VALUE_SENT != 0 {
                drop(inner.value.take());
            }
        }
    }
}
