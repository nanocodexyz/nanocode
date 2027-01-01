use super::*;
use crate::sim::{Mutation, mutated};
use nanocode_platform::MaybeSend;
use nanocode_sync::future::{self, Either};
use nanocode_sync::mpsc;
use std::collections::VecDeque;
use std::ops::{Deref, DerefMut};
use std::sync::OnceLock;

type Job<S> = Box<dyn for<'a> FnOnce(&'a mut S) -> AgentFuture<'a, ()> + Send>;
type Tx<S> = mpsc::UnboundedSender<Desked<S>>;
const LOAN_MSG: &str = "a loan holds its value until it is dropped";

fn stopped<T>(_: T) -> NanocodeError {
    NanocodeError::AgentStopped
}
#[cfg(not(target_family = "wasm"))]
fn start(work: impl Future<Output = ()> + Send + 'static) -> Result<()> {
    let handle = nanocode_platform::Handle::try_current().map_err(provider_error)?;
    handle.spawn(work);
    Ok(())
}
#[cfg(target_family = "wasm")]
fn start(work: impl Future<Output = ()> + 'static) -> Result<()> {
    nanocode_platform::spawn_local(work);
    Ok(())
}
pub(super) struct Owner<S> {
    jobs: mpsc::UnboundedSender<Job<S>>,
}
impl<S: MaybeSend + 'static> Owner<S> {
    pub(super) fn spawn(mut state: S) -> Result<Self> {
        let (jobs, mut rx) = mpsc::unbounded_channel::<Job<S>>();
        start(async move {
            while let Some(job) = rx.recv().await {
                job(&mut state).await;
            }
        })?;
        Ok(Self { jobs })
    }
    pub(super) fn run<R, F>(
        &self,
        job: F,
    ) -> impl Future<Output = Result<R>> + MaybeSend + use<S, R, F>
    where
        R: Send + 'static,
        F: for<'a> FnOnce(&'a mut S) -> AgentFuture<'a, R> + Send + 'static,
    {
        let span = nanocode_trace::Span::current();
        let (mut tx, rx) = oneshot::channel();
        let job: Job<S> = Box::new(move |state| {
            Box::pin(
                async move {
                    if !tx.is_closed() {
                        let work = Box::pin(AssertUnwindSafe(job(state)).catch_unwind());
                        let out = {
                            let done = Box::pin(tx.closed());
                            match future::select(work, done).await {
                                Either::Left((out, _)) => Some(out),
                                Either::Right(_) => None,
                            }
                        };
                        if let Some(out) = out {
                            drop(tx.send(out));
                        }
                    }
                }
                .instrument(span),
            )
        });
        drop(self.jobs.send(job));
        async move {
            match rx.await {
                Ok(Ok(out)) => Ok(out),
                Ok(Err(panic)) => std::panic::resume_unwind(panic),
                Err(_) => Err(NanocodeError::AgentStopped),
            }
        }
    }
    pub(super) fn call<R, F>(
        &self,
        job: F,
    ) -> impl Future<Output = Result<R>> + MaybeSend + use<S, R, F>
    where
        R: Send + 'static,
        F: FnOnce(&mut S) -> R + Send + 'static,
    {
        self.run(move |state| Box::pin(async move { job(state) }))
    }
}
enum Desked<S> {
    Lend(oneshot::Sender<Box<S>>),
    TryLend(oneshot::Sender<Option<Box<S>>>),
    Return(Box<S>),
}
pub(super) struct Desk<S> {
    initial: Slot<Box<S>>,
    messages: OnceLock<Tx<S>>,
    idle: Arc<AtomicBool>,
}
pub(super) struct Lent<S> {
    value: Option<Box<S>>,
    back: Tx<S>,
}
struct Lending<S>(oneshot::Receiver<Box<S>>, Tx<S>);
async fn keep<S>(
    mut here: Option<Box<S>>,
    idle: Arc<AtomicBool>,
    mut rx: mpsc::UnboundedReceiver<Desked<S>>,
) {
    let mut waiting: VecDeque<oneshot::Sender<Box<S>>> = VecDeque::new();
    let mut held = VecDeque::new();
    let mut handle = |msg| match msg {
        Desked::Lend(w) => match here.take() {
            None => {
                waiting.push_back(w);
                (false, false)
            }
            Some(v) => match w.send(v) {
                Ok(()) => (true, false),
                Err(v) => {
                    here = Some(v);
                    (false, true)
                }
            },
        },
        Desked::TryLend(w) => {
            let v = waiting.is_empty().then(|| here.take()).flatten();
            if let Err(Some(v)) = w.send(v) {
                here = Some(v);
            }
            (false, here.is_some())
        }
        Desked::Return(mut v) => {
            assert!(here.is_none(), "a lent value comes back once");
            while let Some(w) = waiting.pop_front() {
                match w.send(v) {
                    Ok(()) => return (false, false),
                    Err(back) => v = back,
                }
            }
            here = Some(v);
            (false, true)
        }
    };
    while let Some(msg) = rx.recv().await {
        let (lent, is_idle) = handle(msg);
        idle.store(is_idle, Ordering::Release);
        if lent && mutated(Mutation::LendBlocksOwner) {
            let mut is_idle = false;
            while let Some(msg) = rx.recv().await {
                if matches!(msg, Desked::Return(_)) {
                    is_idle = handle(msg).1;
                    break;
                }
                held.push_back(msg);
            }
            while let Some(msg) = held.pop_front() {
                is_idle = handle(msg).1;
            }
            idle.store(is_idle, Ordering::Release);
        }
    }
}
impl<S: MaybeSend + 'static> Desk<S> {
    pub(super) fn spawn(state: S) -> Result<Self> {
        #[cfg(not(target_family = "wasm"))]
        nanocode_platform::Handle::try_current().map_err(provider_error)?;
        Ok(Self {
            initial: Slot::new(Some(Box::new(state))),
            messages: OnceLock::new(),
            idle: Arc::new(AtomicBool::new(true)),
        })
    }
    fn channel(&self) -> Result<&Tx<S>> {
        if let Some(m) = self.messages.get() {
            return Ok(m);
        }
        let (tx, rx) = mpsc::unbounded_channel();
        start(keep(self.initial.take(), Arc::clone(&self.idle), rx))?;
        Ok(self.messages.get_or_init(|| tx))
    }
    pub(super) fn busy(&self) -> bool {
        !self.idle.load(Ordering::Acquire)
    }
    pub(super) async fn lend(&self) -> Result<Lent<S>> {
        let back = self.channel()?;
        let (tx, rx) = oneshot::channel();
        back.send(Desked::Lend(tx)).map_err(stopped)?;
        let mut l = Lending(rx, back.clone());
        let v = (&mut l.0).await.map_err(stopped)?;
        Ok(Lent::new(v, back))
    }
    pub(super) async fn try_lend(&self) -> Result<Option<Lent<S>>> {
        let back = self.channel()?;
        let (tx, rx) = oneshot::channel();
        back.send(Desked::TryLend(tx)).map_err(stopped)?;
        let v = rx.await.map_err(stopped)?;
        Ok(v.map(|v| Lent::new(v, back)))
    }
}
impl<S> Lent<S> {
    fn new(v: Box<S>, back: &Tx<S>) -> Self {
        Self {
            value: Some(v),
            back: back.clone(),
        }
    }
}
impl<S> Deref for Lent<S> {
    type Target = S;
    fn deref(&self) -> &S {
        self.value.as_deref().expect(LOAN_MSG)
    }
}
impl<S> DerefMut for Lent<S> {
    fn deref_mut(&mut self) -> &mut S {
        self.value.as_deref_mut().expect(LOAN_MSG)
    }
}
impl<S> Drop for Lent<S> {
    fn drop(&mut self) {
        if let Some(v) = self.value.take() {
            drop(self.back.send(Desked::Return(v)));
        }
    }
}
impl<S> Drop for Lending<S> {
    fn drop(&mut self) {
        self.0.close();
        if let Ok(v) = self.0.try_recv() {
            drop(self.1.send(Desked::Return(v)));
        }
    }
}
