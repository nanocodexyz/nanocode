use crate::sim::{Mutation, mutated};
use nanocode_sys::{
    AtomicBox, AtomicWaker,
    queue::{Consumer, Pop, Queue},
};
use std::{
    fmt,
    future::{Future, poll_fn},
    pin::{Pin, pin},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
};

const CLOSED: usize = 0b001;
const DRAINING: usize = 0b010;
const AGAIN: usize = 0b100;
const FLAG_BITS: u32 = 3;

const GRANTED: usize = 0b001;
const CANCELLED: usize = 0b010;
const SHUT: usize = 0b100;
const NODE_FLAG_BITS: u32 = 3;

struct Node {
    needed: usize,
    state: AtomicUsize,
    waker: AtomicWaker,
}

struct Drainer {
    consumer: Consumer,
    head: Option<Arc<Node>>,
}

pub struct Semaphore {
    word: AtomicUsize,
    queued: AtomicUsize,
    queue: Box<Queue<Arc<Node>>>,
    drainer: AtomicBox<Drainer>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcquireError {
    Closed,
    Busy,
}

impl fmt::Display for AcquireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Closed => "semaphore closed",
            Self::Busy => "no permit came free before the deadline",
        })
    }
}

impl std::error::Error for AcquireError {}

#[derive(Debug, PartialEq, Eq)]
pub enum TryAcquireError {
    Closed,
    NoPermits,
}

impl fmt::Display for TryAcquireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Closed => "semaphore closed",
            Self::NoPermits => "no permits available",
        })
    }
}

impl std::error::Error for TryAcquireError {}

impl fmt::Debug for Semaphore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Semaphore")
            .field("permits", &self.available_permits())
            .finish()
    }
}

enum Assigned {
    Granted,
    Partial,
    Cancelled,
}

impl Semaphore {
    pub const MAX_PERMITS: usize = usize::MAX >> FLAG_BITS;

    #[must_use]
    pub fn new(permits: usize) -> Self {
        assert!(
            permits <= Self::MAX_PERMITS,
            "a semaphore holds at most MAX_PERMITS permits"
        );
        let queue = Box::new(Queue::new());
        let consumer = queue.consumer().expect("new queue has no consumer");
        Self {
            word: AtomicUsize::new(permits << FLAG_BITS),
            queued: AtomicUsize::new(0),
            queue,
            drainer: AtomicBox::new(Some(Box::new(Drainer {
                consumer,
                head: None,
            }))),
        }
    }

    pub fn available_permits(&self) -> usize {
        self.word.load(Ordering::Acquire) >> FLAG_BITS
    }

    pub fn is_closed(&self) -> bool {
        self.word.load(Ordering::Acquire) & CLOSED != 0
    }

    pub fn add_permits(&self, added: usize) {
        if added == 0 {
            return;
        }
        assert!(
            added <= Self::MAX_PERMITS,
            "a semaphore holds at most MAX_PERMITS permits"
        );
        let previous = self.word.fetch_add(added << FLAG_BITS, Ordering::SeqCst);
        assert!(
            (previous >> FLAG_BITS) <= Self::MAX_PERMITS - added,
            "a semaphore holds at most MAX_PERMITS permits"
        );
        if self.queued.load(Ordering::SeqCst) != 0 {
            self.drain();
        }
    }

    pub fn forget_permits(&self, forgotten: usize) -> usize {
        let mut taken = 0;
        let _ = self
            .word
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                taken = forgotten.min(cur >> FLAG_BITS);
                Some(cur - (taken << FLAG_BITS))
            });
        taken
    }

    pub fn close(&self) {
        self.word.fetch_or(CLOSED, Ordering::SeqCst);
        self.drain();
    }

    pub(crate) fn try_take(&self, permits: usize) -> Result<(), TryAcquireError> {
        let mut err = TryAcquireError::NoPermits;
        self.word
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                if cur & CLOSED != 0 {
                    err = TryAcquireError::Closed;
                    None
                } else if cur >> FLAG_BITS < permits {
                    err = TryAcquireError::NoPermits;
                    None
                } else {
                    Some(cur - (permits << FLAG_BITS))
                }
            })
            .map(|_| ())
            .map_err(|_| err)
    }

    fn take_up_to(&self, wanted: usize) -> usize {
        let mut taken = 0;
        let _ = self
            .word
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                taken = wanted.min(cur >> FLAG_BITS);
                (taken > 0 && cur & CLOSED == 0).then(|| cur - (taken << FLAG_BITS))
            });
        taken
    }

    fn drain(&self) {
        let prev = self
            .word
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |cur| {
                Some(if cur & DRAINING != 0 {
                    cur | AGAIN
                } else {
                    (cur | DRAINING) & !AGAIN
                })
            })
            .unwrap_or_default();
        if prev & DRAINING != 0 {
            return;
        }
        loop {
            let mut drainer = self.drainer.take().expect("draining holder owns drainer");
            self.drain_queue(&mut drainer);
            self.drainer.store(Some(drainer));
            let prev = self
                .word
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |cur| {
                    Some(if cur & AGAIN != 0 {
                        cur & !AGAIN
                    } else {
                        cur & !DRAINING
                    })
                })
                .unwrap_or_default();
            if prev & AGAIN == 0 {
                return;
            }
        }
    }

    fn drain_queue(&self, drainer: &mut Drainer) {
        while let Some(node) =
            drainer
                .head
                .take()
                .or_else(|| match self.queue.pop(&mut drainer.consumer) {
                    Pop::Value(node) => Some(node),
                    Pop::Empty | Pop::Pushing => None,
                })
        {
            if self.is_closed() {
                node.state.fetch_or(SHUT, Ordering::AcqRel);
                node.waker.wake();
                continue;
            }
            let state = node.state.load(Ordering::Acquire);
            if state & CANCELLED != 0 {
                continue;
            }
            let taken = self.take_up_to(node.needed - (state >> NODE_FLAG_BITS));
            if taken == 0 {
                drainer.head = Some(node);
                return;
            }
            match Self::assign(&node, taken) {
                Assigned::Granted => {
                    self.queued.fetch_sub(1, Ordering::SeqCst);
                    node.waker.wake();
                }
                Assigned::Partial => {
                    drainer.head = Some(node);
                    return;
                }
                Assigned::Cancelled => {
                    self.word.fetch_add(taken << FLAG_BITS, Ordering::SeqCst);
                }
            }
        }
    }

    fn assign(node: &Node, taken: usize) -> Assigned {
        let mut outcome = Assigned::Cancelled;
        let _ = node
            .state
            .try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                if state & CANCELLED != 0 {
                    outcome = Assigned::Cancelled;
                    return None;
                }
                let assigned = (state >> NODE_FLAG_BITS) + taken;
                assert!(assigned <= node.needed, "waiter assigned at most needed");
                let granted = assigned == node.needed;
                outcome = if granted {
                    Assigned::Granted
                } else {
                    Assigned::Partial
                };
                Some((assigned << NODE_FLAG_BITS) | (state & SHUT) | usize::from(granted))
            });
        outcome
    }

    pub fn try_acquire(&self) -> Result<SemaphorePermit<'_>, TryAcquireError> {
        self.try_acquire_many(1)
    }

    pub fn try_acquire_many(&self, permits: u32) -> Result<SemaphorePermit<'_>, TryAcquireError> {
        self.try_take(permits as usize)?;
        Ok(SemaphorePermit {
            semaphore: self,
            permits,
        })
    }

    pub fn try_acquire_owned(self: Arc<Self>) -> Result<OwnedSemaphorePermit, TryAcquireError> {
        self.try_acquire_many_owned(1)
    }

    pub fn try_acquire_many_owned(
        self: Arc<Self>,
        permits: u32,
    ) -> Result<OwnedSemaphorePermit, TryAcquireError> {
        self.try_take(permits as usize)?;
        Ok(OwnedSemaphorePermit {
            semaphore: self,
            permits,
        })
    }

    pub async fn acquire_within<D: Future<Output = ()>>(
        &self,
        deadline: D,
    ) -> Result<SemaphorePermit<'_>, AcquireError> {
        self.acquire_many_within(1, deadline).await
    }

    pub async fn acquire_many_within<D: Future<Output = ()>>(
        &self,
        permits: u32,
        deadline: D,
    ) -> Result<SemaphorePermit<'_>, AcquireError> {
        self.take_within(permits as usize, deadline).await?;
        Ok(SemaphorePermit {
            semaphore: self,
            permits,
        })
    }

    pub async fn acquire_owned_within<D: Future<Output = ()>>(
        self: Arc<Self>,
        deadline: D,
    ) -> Result<OwnedSemaphorePermit, AcquireError> {
        self.acquire_many_owned_within(1, deadline).await
    }

    pub async fn acquire_many_owned_within<D: Future<Output = ()>>(
        self: Arc<Self>,
        permits: u32,
        deadline: D,
    ) -> Result<OwnedSemaphorePermit, AcquireError> {
        self.take_within(permits as usize, deadline).await?;
        Ok(OwnedSemaphorePermit {
            semaphore: self,
            permits,
        })
    }

    async fn take_within<D: Future<Output = ()>>(
        &self,
        permits: usize,
        deadline: D,
    ) -> Result<(), AcquireError> {
        let mut acquire = pin!(Acquire::new(self, permits));
        let mut deadline = pin!(deadline);
        let bounded = !mutated(Mutation::AcquireIgnoresDeadline);
        poll_fn(|context| {
            if let Poll::Ready(acquired) = acquire.as_mut().poll(context) {
                return Poll::Ready(acquired);
            }
            if bounded && deadline.as_mut().poll(context).is_ready() {
                return Poll::Ready(Err(AcquireError::Busy));
            }
            Poll::Pending
        })
        .await
    }

    pub(crate) fn release(&self, permits: usize) {
        self.add_permits(permits);
    }
}

enum Queued {
    Start,
    Waiting(Arc<Node>),
    Done,
}

pub(crate) struct Acquire<'a> {
    semaphore: &'a Semaphore,
    permits: usize,
    queued: Queued,
}

impl<'a> Acquire<'a> {
    pub(crate) const fn new(semaphore: &'a Semaphore, permits: usize) -> Self {
        Self {
            semaphore,
            permits,
            queued: Queued::Start,
        }
    }

    fn settle(&mut self, node: &Node) -> Poll<Result<(), AcquireError>> {
        if self.semaphore.is_closed() {
            return Poll::Ready(Err(AcquireError::Closed));
        }
        if node.state.load(Ordering::Acquire) & GRANTED != 0 {
            self.queued = Queued::Done;
            return Poll::Ready(Ok(()));
        }
        Poll::Pending
    }
}

impl Future for Acquire<'_> {
    type Output = Result<(), AcquireError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match &this.queued {
            Queued::Done => panic!("an acquire is polled after it finished"),
            Queued::Start => {
                match this.semaphore.try_take(this.permits) {
                    Ok(()) => {
                        this.queued = Queued::Done;
                        return Poll::Ready(Ok(()));
                    }
                    Err(TryAcquireError::Closed) => {
                        this.queued = Queued::Done;
                        return Poll::Ready(Err(AcquireError::Closed));
                    }
                    Err(TryAcquireError::NoPermits) => {}
                }
                let node = Arc::new(Node {
                    needed: this.permits,
                    state: AtomicUsize::new(0),
                    waker: AtomicWaker::new(),
                });
                node.waker.register(context.waker());
                this.semaphore.queued.fetch_add(1, Ordering::SeqCst);
                this.semaphore.queue.push(Arc::clone(&node));
                this.queued = Queued::Waiting(Arc::clone(&node));
                this.semaphore.drain();
                this.settle(&node)
            }
            Queued::Waiting(node) => {
                let node = Arc::clone(node);
                node.waker.register(context.waker());
                this.settle(&node)
            }
        }
    }
}

impl Drop for Acquire<'_> {
    fn drop(&mut self) {
        let Queued::Waiting(node) = &self.queued else {
            return;
        };
        let previous = node.state.fetch_or(CANCELLED, Ordering::AcqRel);
        let returned = if previous & GRANTED != 0 {
            self.permits
        } else {
            self.semaphore.queued.fetch_sub(1, Ordering::SeqCst);
            previous >> NODE_FLAG_BITS
        };
        self.semaphore.release(returned);
    }
}

#[must_use]
pub struct SemaphorePermit<'a> {
    semaphore: &'a Semaphore,
    permits: u32,
}

impl SemaphorePermit<'_> {
    pub fn forget(mut self) {
        self.permits = 0;
    }

    pub const fn num_permits(&self) -> usize {
        self.permits as usize
    }
}

impl Drop for SemaphorePermit<'_> {
    fn drop(&mut self) {
        self.semaphore.release(self.permits as usize);
    }
}

impl fmt::Debug for SemaphorePermit<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SemaphorePermit")
            .field("permits", &self.permits)
            .finish_non_exhaustive()
    }
}

#[must_use]
pub struct OwnedSemaphorePermit {
    semaphore: Arc<Semaphore>,
    permits: u32,
}

impl OwnedSemaphorePermit {
    pub fn forget(mut self) {
        self.permits = 0;
    }

    pub const fn num_permits(&self) -> usize {
        self.permits as usize
    }

    pub const fn semaphore(&self) -> &Arc<Semaphore> {
        &self.semaphore
    }
}

impl Drop for OwnedSemaphorePermit {
    fn drop(&mut self) {
        self.semaphore.release(self.permits as usize);
    }
}

impl fmt::Debug for OwnedSemaphorePermit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnedSemaphorePermit")
            .field("permits", &self.permits)
            .finish_non_exhaustive()
    }
}
