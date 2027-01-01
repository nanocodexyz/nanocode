use std::{
    fmt,
    panic::{AssertUnwindSafe, UnwindSafe},
    pin::{Pin, pin},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Wake, Waker, ready},
};

pub use std::future::{Future, PollFn, Ready, poll_fn, ready};

use nanocode_sys::{AtomicBox, AtomicWaker};

use crate::{
    stream::{Collect, FuturesOrdered, StreamExt},
    waiters::Waiters,
};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub type LocalBoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Either<A, B> {
    Left(A),
    Right(B),
}

impl<A: Future + Unpin, B: Future<Output = A::Output> + Unpin> Future for Either<A, B> {
    type Output = A::Output;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<A::Output> {
        match self.get_mut() {
            Self::Left(left) => Pin::new(left).poll(context),
            Self::Right(right) => Pin::new(right).poll(context),
        }
    }
}

pub trait FutureExt: Future {
    fn map<U, F: FnOnce(Self::Output) -> U>(self, change: F) -> Map<Self, F>
    where
        Self: Sized,
    {
        Map {
            future: Box::pin(self),
            change: Some(change),
        }
    }

    fn boxed<'a>(self) -> BoxFuture<'a, Self::Output>
    where
        Self: Sized + Send + 'a,
    {
        Box::pin(self)
    }

    fn boxed_local<'a>(self) -> LocalBoxFuture<'a, Self::Output>
    where
        Self: Sized + 'a,
    {
        Box::pin(self)
    }

    fn shared(self) -> Shared<Self>
    where
        Self: Sized,
        Self::Output: Clone,
    {
        Shared::new(self)
    }

    fn now_or_never(self) -> Option<Self::Output>
    where
        Self: Sized,
    {
        let mut context = Context::from_waker(Waker::noop());
        match pin!(self).poll(&mut context) {
            Poll::Ready(output) => Some(output),
            Poll::Pending => None,
        }
    }

    fn catch_unwind(self) -> CatchUnwind<Self>
    where
        Self: Sized + UnwindSafe,
    {
        CatchUnwind {
            future: Box::pin(self),
        }
    }

    fn poll_unpin(&mut self, context: &mut Context<'_>) -> Poll<Self::Output>
    where
        Self: Unpin,
    {
        Pin::new(self).poll(context)
    }

    fn left_future<B>(self) -> Either<Self, B>
    where
        Self: Sized,
    {
        Either::Left(self)
    }

    fn right_future<A>(self) -> Either<A, Self>
    where
        Self: Sized,
    {
        Either::Right(self)
    }
}

impl<T: Future + ?Sized> FutureExt for T {}

pub struct Map<Fut, F> {
    future: Pin<Box<Fut>>,
    change: Option<F>,
}

impl<Fut: Future, F: FnOnce(Fut::Output) -> U, U> Future for Map<Fut, F> {
    type Output = U;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<U> {
        let this = self.get_mut();
        assert!(
            this.change.is_some(),
            "Map must not be polled after it returned `Poll::Ready`"
        );
        let output = ready!(this.future.as_mut().poll(context));
        Poll::Ready(this.change.take().expect("change present")(output))
    }
}

pub struct CatchUnwind<Fut> {
    future: Pin<Box<Fut>>,
}

impl<Fut: Future + UnwindSafe> Future for CatchUnwind<Fut> {
    type Output = std::thread::Result<Fut::Output>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let future = &mut self.get_mut().future;
        match std::panic::catch_unwind(AssertUnwindSafe(|| future.as_mut().poll(context))) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(output)) => Poll::Ready(Ok(output)),
            Err(panic) => Poll::Ready(Err(panic)),
        }
    }
}

pub struct Select<A, B> {
    inner: Option<(A, B)>,
}

pub const fn select<A: Future + Unpin, B: Future + Unpin>(first: A, second: B) -> Select<A, B> {
    Select {
        inner: Some((first, second)),
    }
}

impl<A: Future + Unpin, B: Future + Unpin> Future for Select<A, B> {
    type Output = Either<(A::Output, B), (B::Output, A)>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let (first, second) = this.inner.as_mut().expect("cannot poll Select twice");
        if let Poll::Ready(output) = Pin::new(first).poll(context) {
            return Poll::Ready(Either::Left((output, this.inner.take().expect("pair").1)));
        }
        if let Poll::Ready(output) = Pin::new(second).poll(context) {
            return Poll::Ready(Either::Right((output, this.inner.take().expect("pair").0)));
        }
        Poll::Pending
    }
}

enum MaybeDone<F: Future> {
    Future(Pin<Box<F>>),
    Done(F::Output),
    Gone,
}

impl<F: Future> MaybeDone<F> {
    fn poll_done(&mut self, context: &mut Context<'_>) -> bool {
        match self {
            Self::Future(future) => match future.as_mut().poll(context) {
                Poll::Ready(output) => {
                    *self = Self::Done(output);
                    true
                }
                Poll::Pending => false,
            },
            Self::Done(_) => true,
            Self::Gone => panic!("MaybeDone polled after value taken"),
        }
    }

    fn take_output(&mut self) -> F::Output {
        match std::mem::replace(self, Self::Gone) {
            Self::Done(output) => output,
            _ => panic!("a joined future's output is taken once, after it finished"),
        }
    }
}

pub struct Join<A: Future, B: Future> {
    first: MaybeDone<A>,
    second: MaybeDone<B>,
}

pub fn join<A: Future, B: Future>(first: A, second: B) -> Join<A, B> {
    Join {
        first: MaybeDone::Future(Box::pin(first)),
        second: MaybeDone::Future(Box::pin(second)),
    }
}

impl<A: Future, B: Future> Future for Join<A, B> {
    type Output = (A::Output, B::Output);

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.first.poll_done(context) & this.second.poll_done(context) {
            Poll::Ready((this.first.take_output(), this.second.take_output()))
        } else {
            Poll::Pending
        }
    }
}

const JOIN_ALL_POLLED_TOGETHER: usize = 30;

pub struct JoinAll<F: Future> {
    kind: JoinAllKind<F>,
}

enum JoinAllKind<F: Future> {
    Small(Vec<MaybeDone<F>>),
    Big(Collect<FuturesOrdered<F>, Vec<F::Output>>),
}

pub fn join_all<I: IntoIterator>(futures: I) -> JoinAll<I::Item>
where
    I::Item: Future,
{
    let futures = futures.into_iter();
    let kind = match futures.size_hint().1 {
        Some(most) if most <= JOIN_ALL_POLLED_TOGETHER => {
            JoinAllKind::Small(futures.map(|f| MaybeDone::Future(Box::pin(f))).collect())
        }
        _ => JoinAllKind::Big(futures.collect::<FuturesOrdered<_>>().collect()),
    };
    JoinAll { kind }
}

impl<F: Future> Future for JoinAll<F> {
    type Output = Vec<F::Output>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        match &mut self.get_mut().kind {
            JoinAllKind::Small(futures) => {
                if futures
                    .iter_mut()
                    .fold(true, |done, f| f.poll_done(context) && done)
                {
                    Poll::Ready(
                        std::mem::take(futures)
                            .iter_mut()
                            .map(MaybeDone::take_output)
                            .collect(),
                    )
                } else {
                    Poll::Pending
                }
            }
            JoinAllKind::Big(collect) => Pin::new(collect).poll(context),
        }
    }
}

impl<F: Future> FromIterator<F> for JoinAll<F> {
    fn from_iter<T: IntoIterator<Item = F>>(futures: T) -> Self {
        join_all(futures)
    }
}

pub struct SelectAll<Fut> {
    inner: Vec<Fut>,
}

pub fn select_all<I: IntoIterator>(futures: I) -> SelectAll<I::Item>
where
    I::Item: Future + Unpin,
{
    let inner: Vec<_> = futures.into_iter().collect();
    assert!(!inner.is_empty(), "select_all needs at least one future");
    SelectAll { inner }
}

impl<Fut> SelectAll<Fut> {
    #[must_use]
    pub fn into_inner(self) -> Vec<Fut> {
        self.inner
    }
}

impl<Fut: Future + Unpin> Future for SelectAll<Fut> {
    type Output = (Fut::Output, usize, Vec<Fut>);

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let Some((at, output)) = this.inner.iter_mut().enumerate().find_map(|(at, future)| {
            match Pin::new(future).poll(context) {
                Poll::Ready(output) => Some((at, output)),
                Poll::Pending => None,
            }
        }) else {
            return Poll::Pending;
        };
        drop(this.inner.swap_remove(at));
        Poll::Ready((output, at, std::mem::take(&mut this.inner)))
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct Aborted;

impl fmt::Display for Aborted {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("`Abortable` future has been aborted")
    }
}

impl std::error::Error for Aborted {}

#[derive(Debug, Default)]
struct AbortInner {
    waker: AtomicWaker,
    aborted: AtomicBool,
}

#[derive(Debug, Clone)]
pub struct AbortHandle {
    inner: Arc<AbortInner>,
}

#[derive(Debug)]
pub struct AbortRegistration {
    inner: Arc<AbortInner>,
}

impl AbortRegistration {
    #[must_use]
    pub fn handle(&self) -> AbortHandle {
        AbortHandle {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl AbortHandle {
    #[must_use]
    pub fn new_pair() -> (Self, AbortRegistration) {
        let inner = Arc::new(AbortInner::default());
        (
            Self {
                inner: Arc::clone(&inner),
            },
            AbortRegistration { inner },
        )
    }

    pub fn abort(&self) {
        self.inner.aborted.store(true, Ordering::Relaxed);
        self.inner.waker.wake();
    }

    #[must_use]
    pub fn is_aborted(&self) -> bool {
        self.inner.aborted.load(Ordering::Relaxed)
    }
}

pub struct Abortable<T> {
    task: Pin<Box<T>>,
    inner: Arc<AbortInner>,
}

pub fn abortable<Fut: Future>(future: Fut) -> (Abortable<Fut>, AbortHandle) {
    let (handle, registration) = AbortHandle::new_pair();
    (Abortable::new(future, registration), handle)
}

impl<T> Abortable<T> {
    pub fn new(task: T, registration: AbortRegistration) -> Self {
        Self {
            task: Box::pin(task),
            inner: registration.inner,
        }
    }

    #[must_use]
    pub fn is_aborted(&self) -> bool {
        self.inner.aborted.load(Ordering::Relaxed)
    }

    fn try_poll<I>(
        &mut self,
        context: &mut Context<'_>,
        poll: fn(Pin<&mut T>, &mut Context<'_>) -> Poll<I>,
    ) -> Poll<Result<I, Aborted>> {
        if self.is_aborted() {
            return Poll::Ready(Err(Aborted));
        }
        if let Poll::Ready(output) = poll(self.task.as_mut(), context) {
            return Poll::Ready(Ok(output));
        }
        self.inner.waker.register(context.waker());
        if self.is_aborted() {
            Poll::Ready(Err(Aborted))
        } else {
            Poll::Pending
        }
    }
}

impl<Fut: Future> Future for Abortable<Fut> {
    type Output = Result<Fut::Output, Aborted>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        self.get_mut().try_poll(context, Future::poll)
    }
}

impl<St: crate::stream::Stream> crate::stream::Stream for Abortable<St> {
    type Item = St::Item;

    fn poll_next(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<St::Item>> {
        self.get_mut()
            .try_poll(context, crate::stream::Stream::poll_next)
            .map(|polled| polled.ok().flatten())
    }
}

#[derive(Default)]
struct Notifier(Waiters);

impl Wake for Notifier {
    fn wake(self: Arc<Self>) {
        self.0.wake_all();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.wake_all();
    }
}

struct SharedInner<F: Future> {
    future: AtomicBox<Pin<Box<F>>>,
    output: OnceLock<F::Output>,
    poisoned: AtomicBool,
    notifier: Arc<Notifier>,
    waker: Waker,
}

pub struct Shared<F: Future> {
    inner: Option<Arc<SharedInner<F>>>,
    ticket: Option<u64>,
}

struct Poisoner<'a>(&'a AtomicBool, &'a Waiters);

impl Drop for Poisoner<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.store(true, Ordering::SeqCst);
            self.1.wake_all();
        }
    }
}

impl<F: Future> Shared<F> {
    fn new(future: F) -> Self {
        let notifier = Arc::new(Notifier::default());
        Self {
            inner: Some(Arc::new(SharedInner {
                future: AtomicBox::new(Some(Box::new(Box::pin(future)))),
                output: OnceLock::new(),
                poisoned: AtomicBool::new(false),
                waker: Waker::from(Arc::clone(&notifier)),
                notifier,
            })),
            ticket: None,
        }
    }

    #[must_use]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        self.inner
            .as_ref()
            .zip(other.inner.as_ref())
            .is_some_and(|(a, b)| Arc::ptr_eq(a, b))
    }

    #[must_use]
    pub fn peek(&self) -> Option<&F::Output> {
        let inner = self.inner.as_ref()?;
        assert!(
            !inner.poisoned.load(Ordering::SeqCst),
            "inner future panicked during poll"
        );
        inner.output.get()
    }
}

impl<F: Future> Shared<F>
where
    F::Output: Clone,
{
    fn take_or_clone(&mut self) -> F::Output {
        let inner = self.inner.take().expect("shared inner present");
        if let Some(ticket) = self.ticket.take() {
            inner.notifier.0.remove(ticket);
        }
        match Arc::try_unwrap(inner) {
            Ok(inner) => inner.output.into_inner().expect("output set"),
            Err(inner) => inner.output.get().expect("output set").clone(),
        }
    }
}

impl<F: Future> Clone for Shared<F> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            ticket: None,
        }
    }
}

impl<F: Future> Drop for Shared<F> {
    fn drop(&mut self) {
        if let (Some(inner), Some(ticket)) = (self.inner.as_ref(), self.ticket.take()) {
            inner.notifier.0.remove(ticket);
        }
    }
}

impl<F: Future> Future for Shared<F>
where
    F::Output: Clone,
{
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<F::Output> {
        let this = self.get_mut();
        let inner = Arc::clone(
            this.inner
                .as_ref()
                .expect("Shared future polled again after completion"),
        );
        if inner.output.get().is_some() {
            return Poll::Ready(this.take_or_clone());
        }
        this.ticket = Some(inner.notifier.0.register(this.ticket, context.waker()));
        let Some(mut future) = inner.future.take() else {
            assert!(
                !inner.poisoned.load(Ordering::SeqCst),
                "inner future panicked during poll"
            );
            return if inner.output.get().is_some() {
                Poll::Ready(this.take_or_clone())
            } else {
                Poll::Pending
            };
        };
        let poisoner = Poisoner(&inner.poisoned, &inner.notifier.0);
        let polled = (*future)
            .as_mut()
            .poll(&mut Context::from_waker(&inner.waker));
        drop(poisoner);
        match polled {
            Poll::Pending => {
                inner.future.store(Some(future));
                Poll::Pending
            }
            Poll::Ready(output) => {
                drop(future);
                assert!(inner.output.set(output).is_ok(), "one poller sets output");
                inner.notifier.0.wake_all();
                drop(inner);
                Poll::Ready(this.take_or_clone())
            }
        }
    }
}

impl<Fut, F> Unpin for Map<Fut, F> {}
impl<A: Future, B: Future> Unpin for Join<A, B> {}
impl<F: Future> Unpin for JoinAll<F> {}
impl<Fut> Unpin for SelectAll<Fut> {}
