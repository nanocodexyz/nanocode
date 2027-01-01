use std::{
    collections::BTreeMap,
    convert::Infallible,
    fmt,
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicIsize, AtomicU64, AtomicUsize, Ordering},
    },
};

#[cfg(not(target_family = "wasm"))]
mod backoff;
pub mod broadcast;
mod budget;
mod external;
pub mod future;
mod in_order;
#[cfg(not(target_family = "wasm"))]
mod lanes;
mod map;
pub mod mpsc;
mod notify;
mod once_cell;
pub mod oneshot;
mod ordered;
#[doc(hidden)]
pub mod select;
mod semaphore;
mod shared;
#[doc(hidden)]
pub mod sim;
pub mod sink;
pub mod sort;
#[cfg(not(target_family = "wasm"))]
mod splice;
pub mod stream;
mod text;
pub mod unbounded;
mod unordered;
mod vector;
mod waiters;
mod wakes;
pub mod watch;
mod weighed;

#[cfg(not(target_family = "wasm"))]
pub use backoff::{Backoff, retry};
pub use budget::{Budget, Evict, Reservation, TooLarge};
pub use external::{
    ExternalBlob, ExternalStore, FrameSlice, Pages, RowSource, Rows, SectionBytes, external_put,
    external_put_raw, external_put_uncompressed, external_put_uncompressed_raw, external_store,
    install_external_store, install_row_source, row_loads, row_parts, row_source,
};
pub use future::FutureExt;
pub use in_order::{InOrder, join_in_order, try_join_in_order};
#[cfg(not(target_family = "wasm"))]
pub use lanes::{Bounds, Lanes, together};
pub use map::AtomMap;
#[cfg(not(target_family = "wasm"))]
pub use map::{Kept, Throttle};
pub use nanocode_sys::AtomicWaker;
pub use nanocode_sys::{Guard, Swap, SwapOption};
pub use notify::{Notified, Notify};
pub use once_cell::{OnceCell, SetError, SetOnce, SetOnceError};
pub use ordered::{OrdMap, OrdSet};
pub use semaphore::{
    AcquireError, OwnedSemaphorePermit, Semaphore, SemaphorePermit, TryAcquireError,
};
pub use shared::{Map, Set};
pub use sink::{Sink, SinkExt};
#[cfg(not(target_family = "wasm"))]
pub use splice::{Duplex, pipe, splice};
pub use stream::{Stream, StreamExt, TryStream, TryStreamExt};
pub use text::SharedStr;
pub use vector::Vector;
pub use wakes::{Wake, WakeHub, WakeOutbox, Wakes, Wakeup, Wakeups, woken};
pub use weighed::Weighed;

use future::Shared;
use nanocode_sys::Enclosed;

pub struct Armed<T: ?Sized> {
    armed: AtomicBool,
    value: Atom<Option<Arc<T>>>,
}

impl<T: ?Sized> Default for Armed<T> {
    fn default() -> Self {
        Self {
            armed: AtomicBool::new(false),
            value: Atom::new(None),
        }
    }
}

impl<T: ?Sized> Armed<T> {
    pub fn arm(&self, value: Arc<T>) {
        self.value.set(Some(value));
        self.armed.store(true, Ordering::Release);
    }

    #[must_use]
    pub fn get(&self) -> Option<Arc<T>> {
        self.armed
            .load(Ordering::Acquire)
            .then(|| (*self.value.get()).clone())
            .flatten()
    }
}

pub struct Signal {
    finish: Slot<oneshot::Sender<()>>,
    finished: Shared<oneshot::Receiver<()>>,
}

impl Default for Signal {
    fn default() -> Self {
        Self::new()
    }
}

impl Signal {
    #[must_use]
    pub fn new() -> Self {
        let (finish, finished) = oneshot::channel();
        Self {
            finish: Slot::new(Some(finish)),
            finished: finished.shared(),
        }
    }

    pub fn fire(&self) {
        drop(self.finish.take());
    }

    #[must_use]
    pub fn is_fired(&self) -> bool {
        self.finish.is_empty()
    }

    pub async fn wait(&self) {
        let _ = self.finished.clone().await;
    }
}

pub struct Atom<T>(Enclosed<T>);

impl<T: Default> Default for Atom<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T: fmt::Debug> fmt::Debug for Atom<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Atom").field(&self.0.load_full()).finish()
    }
}

impl<T> Atom<T> {
    pub fn new(value: T) -> Self {
        Self(Enclosed::from_pointee(value))
    }

    #[must_use]
    pub fn get(&self) -> Arc<T> {
        self.0.load_full()
    }

    pub fn read<R>(&self, read: impl FnOnce(&T) -> R) -> R {
        self.0.with(read)
    }

    pub fn set(&self, value: T) -> Arc<T> {
        self.0.swap(Arc::new(value))
    }
}

impl<T: Clone> Atom<T> {
    pub fn update<R>(&self, mut change: impl FnMut(&mut T) -> R) -> R {
        let Ok(output) = self.modify(|value| Ok::<_, Infallible>(change(value)));
        output
    }

    pub fn try_update<R>(&self, mut change: impl FnMut(&mut T) -> Option<R>) -> Option<R> {
        self.modify(|value| change(value).ok_or(())).ok()
    }

    pub fn modify<R, E>(&self, mut change: impl FnMut(&mut T) -> Result<R, E>) -> Result<R, E> {
        let mut current = self.0.load_full();
        loop {
            let mut next = T::clone(&current);
            let output = change(&mut next)?;
            let previous = self.0.compare_and_swap(&current, Arc::new(next));
            if Arc::ptr_eq(&previous, &current) {
                return Ok(output);
            }
            current = previous;
        }
    }
}

pub struct Slot<T> {
    value: nanocode_sys::AtomicBox<T>,
    occupied: AtomicIsize,
}

impl<T> Default for Slot<T> {
    fn default() -> Self {
        Self::new(None)
    }
}

impl<T> Slot<T> {
    #[must_use]
    pub fn new(value: Option<T>) -> Self {
        Self {
            occupied: AtomicIsize::new(isize::from(value.is_some())),
            value: nanocode_sys::AtomicBox::new(value.map(Box::new)),
        }
    }

    pub fn put(&self, value: T) -> Option<T> {
        let previous = self.value.swap(Some(Box::new(value)));
        if previous.is_none() {
            self.occupied.fetch_add(1, Ordering::SeqCst);
        }
        previous.map(|p| *p)
    }

    pub fn take(&self) -> Option<T> {
        let value = self.value.swap(None)?;
        self.occupied.fetch_sub(1, Ordering::SeqCst);
        Some(*value)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.occupied.load(Ordering::SeqCst) <= 0
    }
}

struct Draining<'a>(&'a AtomicBool);

impl Drop for Draining<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

pub struct Ordered<T> {
    pending: Atom<BTreeMap<u64, Arc<Slot<T>>>>,
    next: AtomicU64,
    draining: AtomicBool,
}

impl<T> Ordered<T> {
    #[must_use]
    pub fn new(first: u64) -> Self {
        Self {
            pending: Atom::default(),
            next: AtomicU64::new(first),
            draining: AtomicBool::new(false),
        }
    }

    pub fn publish(&self, ticket: u64, value: T, deliver: impl Fn(T)) {
        let value = Arc::new(Slot::new(Some(value)));
        self.pending.update(|pending| {
            pending.insert(ticket, Arc::clone(&value));
        });
        while !self.draining.swap(true, Ordering::SeqCst) {
            {
                let _draining = Draining(&self.draining);
                loop {
                    let next = self.next.load(Ordering::SeqCst);
                    let Some(ready) = self.pending.try_update(|pending| pending.remove(&next))
                    else {
                        break;
                    };
                    self.next.store(next.wrapping_add(1), Ordering::SeqCst);
                    if let Some(value) = ready.take() {
                        deliver(value);
                    }
                }
            }
            let next = self.next.load(Ordering::SeqCst);
            if !self.pending.read(|pending| pending.contains_key(&next)) {
                return;
            }
        }
    }
}

struct Node<T> {
    value: T,
    next: Option<Arc<Self>>,
}

pub struct Inbox<T> {
    head: SwapOption<Node<T>>,
}

impl<T> Default for Inbox<T> {
    fn default() -> Self {
        Self {
            head: SwapOption::empty(),
        }
    }
}

impl<T> Drop for Inbox<T> {
    fn drop(&mut self) {
        let mut next = self.head.swap(None);
        while let Some(node) = next.take() {
            if let Ok(node) = Arc::try_unwrap(node) {
                next = node.next;
            }
        }
    }
}

impl<T: Clone> Inbox<T> {
    pub fn push(&self, value: T) {
        let mut node = Arc::new(Node { value, next: None });
        loop {
            let head = self.head.load_full();
            if let Some(unpublished) = Arc::get_mut(&mut node) {
                unpublished.next.clone_from(&head);
            }
            let previous = self.head.compare_and_swap(&head, Some(Arc::clone(&node)));
            if previous.as_ref().map(Arc::as_ptr) == head.as_ref().map(Arc::as_ptr) {
                return;
            }
        }
    }

    pub fn drain(&self) -> Vec<T> {
        let mut values = Vec::new();
        if self.head.load().is_none() {
            return values;
        }
        let mut next = self.head.swap(None);
        while let Some(node) = next.take() {
            match Arc::try_unwrap(node) {
                Ok(node) => {
                    values.push(node.value);
                    next = node.next;
                }
                Err(shared) => {
                    values.push(shared.value.clone());
                    next.clone_from(&shared.next);
                }
            }
        }
        values.reverse();
        values
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.head.load().is_none()
    }

    pub fn any(&self, mut predicate: impl FnMut(&T) -> bool) -> bool {
        let mut next = self.head.load_full();
        while let Some(node) = next.take() {
            if predicate(&node.value) {
                return true;
            }
            next.clone_from(&node.next);
        }
        false
    }
}

struct Flight<T> {
    done: Signal,
    result: SwapOption<T>,
}

pub struct SingleFlight<T> {
    running: SwapOption<Flight<T>>,
}

impl<T> Default for SingleFlight<T> {
    fn default() -> Self {
        Self {
            running: SwapOption::empty(),
        }
    }
}

struct Leading<'a, T> {
    owner: &'a SingleFlight<T>,
    flight: Arc<Flight<T>>,
}

impl<T> Drop for Leading<'_, T> {
    fn drop(&mut self) {
        self.owner.running.rcu(|running| match running {
            Some(current) if Arc::ptr_eq(current, &self.flight) => None,
            other => other.clone(),
        });
        self.flight.done.fire();
    }
}

impl<T: Clone> SingleFlight<T> {
    pub async fn run<F: FnOnce() -> Fut, Fut: Future<Output = T>>(&self, start: F) -> T {
        let mut start = Some(start);
        loop {
            let flight = Arc::new(Flight {
                done: Signal::new(),
                result: SwapOption::empty(),
            });
            let previous = self
                .running
                .rcu(|running| running.clone().or_else(|| Some(Arc::clone(&flight))));
            if let Some(running) = previous {
                running.done.wait().await;
                if let Some(result) = running.result.load_full() {
                    return T::clone(&result);
                }
                continue;
            }
            let Some(start) = start.take() else {
                continue;
            };
            let leading = Leading {
                owner: self,
                flight: Arc::clone(&flight),
            };
            let outcome = start().await;
            flight.result.store(Some(Arc::new(outcome.clone())));
            drop(leading);
            return outcome;
        }
    }
}

#[cfg(not(target_family = "wasm"))]
type Job<S> =
    Box<dyn for<'a> FnOnce(&'a mut S) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> + Send>;
#[cfg(target_family = "wasm")]
type Job<S> = Box<dyn for<'a> FnOnce(&'a mut S) -> Pin<Box<dyn Future<Output = ()> + 'a>> + Send>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Stopped;

impl fmt::Display for Stopped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the owning task stopped")
    }
}

impl std::error::Error for Stopped {}

pub struct Actor<S> {
    jobs: mpsc::UnboundedSender<Job<S>>,
}

impl<S> Clone for Actor<S> {
    fn clone(&self) -> Self {
        Self {
            jobs: self.jobs.clone(),
        }
    }
}

#[cfg(target_family = "wasm")]
async fn run_reply<R>(mut sender: oneshot::Sender<R>, work: Pin<Box<dyn Future<Output = R> + '_>>) {
    if sender.is_closed() {
        return;
    }
    let output = match future::select(work, Box::pin(sender.closed())).await {
        future::Either::Left((output, _)) => Some(output),
        future::Either::Right(_) => None,
    };
    if let Some(output) = output {
        drop(sender.send(output));
    }
}

impl<S: 'static> Actor<S> {
    #[cfg(not(target_family = "wasm"))]
    pub fn spawn(state: S) -> std::io::Result<Self>
    where
        S: Send,
    {
        let runtime = nanocode_platform::Handle::try_current().map_err(std::io::Error::other)?;
        let (jobs, received) = mpsc::unbounded_channel();
        runtime.spawn(Self::serve(state, received));
        Ok(Self { jobs })
    }

    #[cfg(target_family = "wasm")]
    pub fn spawn(state: S) -> std::io::Result<Self> {
        let (jobs, received) = mpsc::unbounded_channel();
        nanocode_platform::spawn_local(Self::serve(state, received));
        Ok(Self { jobs })
    }

    async fn serve(mut state: S, mut jobs: mpsc::UnboundedReceiver<Job<S>>) {
        while let Some(job) = jobs.recv().await {
            job(&mut state).await;
        }
    }

    fn enqueue<R>(
        &self,
        job: Job<S>,
        receiver: oneshot::Receiver<R>,
    ) -> impl Future<Output = Result<R, Stopped>> + use<R, S> {
        let sent = self.jobs.send(job).is_ok();
        async move {
            if !sent {
                return Err(Stopped);
            }
            receiver.await.map_err(|_| Stopped)
        }
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn run<R, F>(
        &self,
        job: F,
    ) -> impl Future<Output = Result<R, Stopped>> + Send + use<R, F, S>
    where
        S: Send,
        R: Send + 'static,
        F: for<'a> FnOnce(&'a mut S) -> Pin<Box<dyn Future<Output = R> + Send + 'a>>
            + Send
            + 'static,
    {
        let (mut sender, receiver) = oneshot::channel();
        let job: Job<S> = Box::new(move |state| {
            Box::pin(async move {
                if sender.is_closed() {
                    return;
                }
                let output = match future::select(job(state), Box::pin(sender.closed())).await {
                    future::Either::Left((output, _)) => Some(output),
                    future::Either::Right(_) => None,
                };
                if let Some(output) = output {
                    drop(sender.send(output));
                }
            })
        });
        self.enqueue(job, receiver)
    }

    #[cfg(target_family = "wasm")]
    pub fn run<R, F>(&self, job: F) -> impl Future<Output = Result<R, Stopped>> + use<R, F, S>
    where
        R: Send + 'static,
        F: for<'a> FnOnce(&'a mut S) -> Pin<Box<dyn Future<Output = R> + 'a>> + Send + 'static,
    {
        let (sender, receiver) = oneshot::channel();
        let job: Job<S> = Box::new(move |state| Box::pin(run_reply(sender, job(state))));
        self.enqueue(job, receiver)
    }

    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.jobs.is_closed()
    }
}

type Letter<S> = Box<dyn FnOnce(&mut S) + Send>;

const MAILBOX_BUDGET: usize = 128;

struct Desk<S> {
    state: S,
    letters: mpsc::UnboundedReceiver<Letter<S>>,
}

struct Mailroom<S> {
    desk: nanocode_sys::AtomicBox<Desk<S>>,
    letters: mpsc::UnboundedSender<Letter<S>>,
    queued: AtomicUsize,
}

pub struct Mailbox<S>(Arc<Mailroom<S>>);

impl<S> Clone for Mailbox<S> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<S: Default> Default for Mailbox<S> {
    fn default() -> Self {
        Self::new(S::default())
    }
}

impl<S> Mailbox<S> {
    #[must_use]
    pub fn new(state: S) -> Self {
        let (letters, received) = mpsc::unbounded_channel();
        Self(Arc::new(Mailroom {
            desk: nanocode_sys::AtomicBox::new(Some(Box::new(Desk {
                state,
                letters: received,
            }))),
            letters,
            queued: AtomicUsize::new(0),
        }))
    }

    #[must_use]
    pub fn queued(&self) -> usize {
        self.0.queued.load(Ordering::Acquire)
    }
}

impl<S: Send + 'static> Mailbox<S> {
    pub fn send(&self, job: impl FnOnce(&mut S) + Send + 'static) {
        if self.0.letters.send(Box::new(job)).is_ok()
            && self.0.queued.fetch_add(1, Ordering::AcqRel) == 0
        {
            deliver(&self.0, hand_off::<S>, 1);
        }
    }

    pub fn call<R, F>(&self, job: F) -> impl Future<Output = R> + Send + use<R, F, S>
    where
        R: Send + 'static,
        F: FnOnce(&mut S) -> R + Send + 'static,
    {
        let (reply, mut receiver) = oneshot::channel();
        self.send(move |state| {
            if !reply.is_closed() {
                drop(reply.send(job(state)));
            }
        });
        async move {
            let reply = match receiver.try_recv() {
                Err(oneshot::error::TryRecvError::Empty) => receiver.await.ok(),
                reply => reply.ok(),
            };
            reply.expect("a mailbox job panicked before it replied")
        }
    }
}

fn deliver<S>(room: &Arc<Mailroom<S>>, hand_off: fn(&Arc<Mailroom<S>>) -> bool, inline: usize) {
    let mut budget = inline;
    loop {
        let Some(mut desk) = room.desk.take() else {
            return;
        };
        let delivered = desk.letters.try_recv().is_ok_and(|letter| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| letter(&mut desk.state)))
                .is_ok()
        });
        room.desk.store(Some(desk));
        if room.queued.fetch_sub(1, Ordering::AcqRel) == 1 {
            return;
        }
        if delivered {
            budget -= 1;
        }
        if budget == 0 {
            if hand_off(room) {
                return;
            }
            budget = MAILBOX_BUDGET;
        }
    }
}

#[cfg(not(target_family = "wasm"))]
fn hand_off<S: Send + 'static>(room: &Arc<Mailroom<S>>) -> bool {
    let Ok(runtime) = nanocode_platform::Handle::try_current() else {
        return false;
    };
    let room = Arc::clone(room);
    runtime.spawn(async move { deliver(&room, hand_off::<S>, MAILBOX_BUDGET) });
    true
}

#[cfg(target_family = "wasm")]
fn hand_off<S: Send + 'static>(room: &Arc<Mailroom<S>>) -> bool {
    let room = Arc::clone(room);
    nanocode_platform::spawn_local(async move { deliver(&room, hand_off::<S>, MAILBOX_BUDGET) });
    true
}

#[cfg(not(target_family = "wasm"))]
mod native {
    use super::*;
    use std::{
        collections::HashMap,
        task::{Context, Poll, Wake, Waker},
        thread::{self, Thread, ThreadId},
        time::{Duration, Instant},
    };

    struct Unpark(Thread);

    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.unpark();
        }
    }

    pub fn block_on<F: Future>(future: F) -> F::Output {
        let waker = Waker::from(Arc::new(Unpark(thread::current())));
        let mut context = Context::from_waker(&waker);
        let mut future = std::pin::pin!(future);
        loop {
            if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
                return output;
            }
            thread::park();
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    enum Owner {
        Task(nanocode_executor::Id),
        Thread(ThreadId),
    }

    #[derive(Clone)]
    struct Held {
        claim: u64,
        count: usize,
    }

    #[derive(Default)]
    struct Claims {
        owners: Atom<HashMap<Owner, Held>>,
        next: AtomicU64,
    }

    fn owner() -> Owner {
        nanocode_executor::try_id()
            .map_or_else(|| Owner::Thread(thread::current().id()), Owner::Task)
    }

    #[derive(Clone, Default)]
    pub struct Reentry(Arc<Claims>);

    impl Reentry {
        #[must_use]
        pub fn held_here(&self) -> Option<u64> {
            let owner = owner();
            self.0
                .owners
                .read(|owners| owners.get(&owner).map(|held| held.claim))
        }

        #[must_use]
        pub fn claim(&self) -> Claim {
            let owner = owner();
            let claim = self.0.next.fetch_add(1, Ordering::Relaxed) + 1;
            self.0.owners.update(|owners| {
                let held = owners.entry(owner).or_insert(Held { claim, count: 0 });
                held.claim = claim;
                held.count += 1;
            });
            Claim(self.clone(), owner)
        }
    }

    pub struct Claim(Reentry, Owner);

    impl Drop for Claim {
        fn drop(&mut self) {
            let Self(holder, owner) = self;
            holder.0.owners.update(|owners| {
                if let Some(held) = owners.get_mut(owner) {
                    held.count = held.count.saturating_sub(1);
                    if held.count == 0 {
                        owners.remove(owner);
                    }
                }
            });
        }
    }

    async fn detached<T: Send + 'static>(future: impl Future<Output = T> + Send + 'static) -> T {
        let Some(host) = nanocode_platform::host() else {
            return match nanocode_platform::spawn_task(future).await {
                Ok(output) => output,
                Err(stopped) => match stopped.try_into_panic() {
                    Ok(panic) => std::panic::resume_unwind(panic),
                    Err(cancelled) => std::panic::resume_unwind(Box::new(cancelled.to_string())),
                },
            };
        };
        let (sent, received) = oneshot::channel();
        host.spawn(Box::pin(async move {
            drop(sent.send(future.await));
        }));
        received
            .await
            .unwrap_or_else(|stopped| std::panic::resume_unwind(Box::new(stopped.to_string())))
    }

    type RecentRead<V, E> = Shared<future::BoxFuture<'static, Result<V, Arc<E>>>>;
    type RecentReads<V, E> = map::Aged<Arc<str>, RecentRead<V, E>>;

    pub struct Recent<V, E> {
        reads: Atom<RecentReads<V, E>>,
        ttl: Duration,
        kept: usize,
    }

    impl<V: Clone + Send + Sync + 'static, E: Send + Sync + 'static> Recent<V, E> {
        pub fn new(ttl: Duration, kept: usize) -> Self {
            Self {
                reads: Atom::new(map::Aged::default()),
                ttl,
                kept,
            }
        }

        pub fn peek(&self, key: &str) -> Option<V> {
            let now = nanocode_platform::now();
            self.reads.read(|reads| {
                reads
                    .fresh(key, now, self.ttl)?
                    .peek()?
                    .as_ref()
                    .ok()
                    .cloned()
            })
        }

        pub fn keep(&self, key: &str, value: V) {
            let read: RecentRead<V, E> = future::ready(Ok(value)).boxed().shared();
            let _ = read.clone().now_or_never();
            let now = nanocode_platform::now();
            let key: Arc<str> = key.into();
            self.reads.update(|reads| {
                reads.put(Arc::clone(&key), now, read.clone(), self.ttl, self.kept);
            });
        }

        pub async fn get<F: Future<Output = Result<V, E>> + Send + 'static>(
            &self,
            key: &str,
            read: impl FnOnce() -> F,
        ) -> Result<V, Arc<E>> {
            self.get_if(key, |_| true, read).await
        }

        pub async fn get_if<F: Future<Output = Result<V, E>> + Send + 'static>(
            &self,
            key: &str,
            keep: impl Fn(&V) -> bool,
            read: impl FnOnce() -> F,
        ) -> Result<V, Arc<E>> {
            let now = nanocode_platform::now();
            let shared = match self
                .reads
                .read(|reads| reads.fresh(key, now, self.ttl).cloned())
            {
                Some(shared) => shared,
                None => {
                    let reading = read();
                    let started: RecentRead<V, E> =
                        async move { detached(reading).await.map_err(Arc::new) }
                            .boxed()
                            .shared();
                    let owned: Arc<str> = key.into();
                    self.reads.update(|reads| {
                        if let Some(existing) = reads.fresh(key, now, self.ttl) {
                            return existing.clone();
                        }
                        reads.put(
                            Arc::clone(&owned),
                            now,
                            started.clone(),
                            self.ttl,
                            self.kept,
                        );
                        started.clone()
                    })
                }
            };
            let value = shared.clone().await;
            let ours = |reads: &RecentReads<V, E>| {
                reads.held(key).is_some_and(|held| held.ptr_eq(&shared))
            };
            if value.as_ref().map_or(true, |v| !keep(v)) && self.reads.read(ours) {
                self.reads.update(|reads| {
                    if ours(reads) {
                        reads.remove(key);
                    }
                });
            }
            value
        }
    }

    struct Waiter<V, E, C> {
        answer: oneshot::Sender<Result<Arc<V>, E>>,
        context: C,
    }

    type Waiting<V, E, C> = crate::Map<Arc<str>, crate::Vector<Arc<Slot<Waiter<V, E, C>>>>>;

    pub struct Coalesce<V, E, C = ()>(Atom<Waiting<V, E, C>>);

    impl<V, E, C> Default for Coalesce<V, E, C> {
        fn default() -> Self {
            Self(Atom::new(crate::Map::new()))
        }
    }

    impl<V, E, C> Coalesce<V, E, C>
    where
        V: Send + Sync + 'static,
        E: Clone + Send + From<Stopped> + 'static,
        C: Clone + Send + 'static,
    {
        pub async fn read<F, Fut>(
            self: &Arc<Self>,
            key: &str,
            context: C,
            read: F,
        ) -> Result<Arc<V>, E>
        where
            F: Fn(C) -> Fut + Send + Sync + 'static,
            Fut: Future<Output = Result<V, E>> + Send + 'static,
        {
            let (answer, answered) = oneshot::channel();
            let waiter = Arc::new(Slot::new(Some(Waiter { answer, context })));
            let key: Arc<str> = key.into();
            let lead = self.0.update(|waiting| match waiting.get_mut(&key) {
                Some(next) => {
                    next.push_back(Arc::clone(&waiter));
                    false
                }
                None => {
                    waiting.insert(Arc::clone(&key), crate::Vector::new());
                    true
                }
            });
            if lead && let Some(waiter) = waiter.take() {
                nanocode_platform::spawn(Arc::clone(self).serve(key, read, vec![waiter]));
            }
            answered.await.unwrap_or_else(|_| Err(E::from(Stopped)))
        }

        async fn serve<F, Fut>(
            self: Arc<Self>,
            key: Arc<str>,
            read: F,
            mut answers: Vec<Waiter<V, E, C>>,
        ) where
            F: Fn(C) -> Fut + Send + Sync + 'static,
            Fut: Future<Output = Result<V, E>> + Send + 'static,
        {
            let mut running = Serving {
                coalesce: Arc::clone(&self),
                key,
                served: false,
            };
            while let Some(context) = answers.first().map(|w| w.context.clone()) {
                let answer = read(context).await.map(Arc::new);
                for waiter in answers {
                    drop(waiter.answer.send(answer.clone()));
                }
                let next = self.0.update(|waiting| {
                    let next = waiting
                        .get_mut(&running.key)
                        .map(std::mem::take)
                        .unwrap_or_default();
                    if next.is_empty() {
                        waiting.remove(&running.key);
                    }
                    next
                });
                answers = next.iter().filter_map(|w| w.take()).collect();
            }
            running.served = true;
        }
    }

    struct Serving<V, E, C> {
        coalesce: Arc<Coalesce<V, E, C>>,
        key: Arc<str>,
        served: bool,
    }

    impl<V, E, C> Drop for Serving<V, E, C> {
        fn drop(&mut self) {
            if self.served {
                return;
            }
            let queued = self.coalesce.0.update(|waiting| waiting.remove(&self.key));
            for waiter in queued.iter().flatten() {
                drop(waiter.take());
            }
        }
    }

    #[derive(Clone)]
    struct Fetched<T> {
        value: Option<T>,
        at: Option<Instant>,
        refreshing: bool,
    }

    type Fetches<T> = Arc<Atom<map::Aged<Arc<str>, Fetched<T>>>>;

    pub struct Refreshed<T> {
        entries: Fetches<T>,
        max_read: Duration,
        kept: usize,
    }

    struct Refreshing<T: Clone> {
        entries: Fetches<T>,
        key: Arc<str>,
        value: Option<T>,
        kept: usize,
    }

    impl<T: Clone> Drop for Refreshing<T> {
        fn drop(&mut self) {
            let value = self.value.take();
            let now = nanocode_platform::now();
            self.entries.update(|entries| {
                if let Some(entry) = entries.held(&self.key) {
                    let mut entry = entry.clone();
                    entry.refreshing = false;
                    entry.at = Some(now);
                    if value.is_some() {
                        entry.value.clone_from(&value);
                    }
                    entries.put(Arc::clone(&self.key), now, entry, Duration::MAX, self.kept);
                }
            });
        }
    }

    impl<T: Clone + Send + Sync + 'static> Refreshed<T> {
        pub fn new(max_read: Duration, kept: usize) -> Self {
            Self {
                entries: Arc::new(Atom::new(map::Aged::default())),
                max_read,
                kept,
            }
        }

        pub fn now(
            &self,
            key: &str,
            fresh: Duration,
            read: impl Future<Output = Option<T>> + Send + 'static,
        ) -> Option<T> {
            self.now_unless(key, fresh, |_| false, read)
        }

        pub fn now_unless(
            &self,
            key: &str,
            fresh: Duration,
            outdated: impl FnOnce(&T) -> bool,
            read: impl Future<Output = Option<T>> + Send + 'static,
        ) -> Option<T> {
            let (stale, held) = self.entries.read(|entries| match entries.held(key) {
                None => (true, None),
                Some(entry) => (
                    entry
                        .at
                        .is_none_or(|at| nanocode_platform::elapsed(at) >= fresh)
                        || entry.value.as_ref().is_some_and(outdated),
                    Some((entry.refreshing, entry.value.clone())),
                ),
            });
            if let Some((refreshing, value)) = held
                && (!stale || refreshing)
            {
                return value;
            }
            let key: Arc<str> = key.into();
            let now = nanocode_platform::now();
            let (refresh, value) = self.entries.update(|entries| {
                let mut entry = entries.held(&key).cloned().unwrap_or(Fetched {
                    value: None,
                    at: None,
                    refreshing: false,
                });
                let refresh = stale && !entry.refreshing;
                let value = entry.value.clone();
                entry.refreshing |= refresh;
                entries.put(Arc::clone(&key), now, entry, Duration::MAX, self.kept);
                (refresh, value)
            });
            if refresh {
                let mut refreshing = Refreshing {
                    entries: Arc::clone(&self.entries),
                    key,
                    value: None,
                    kept: self.kept,
                };
                let max_read = self.max_read;
                nanocode_platform::spawn(async move {
                    refreshing.value = nanocode_platform::timeout(max_read, read)
                        .await
                        .ok()
                        .flatten();
                    drop(refreshing);
                });
            }
            value
        }
    }
}

#[cfg(not(target_family = "wasm"))]
pub use native::{Claim, Coalesce, Recent, Reentry, Refreshed, block_on};
