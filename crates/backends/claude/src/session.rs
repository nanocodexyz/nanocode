use crate::sim::{Mutation, mutated};
use nanocode_agent_core::{NanocodeError, Result};
use nanocode_platform::MaybeSend;
use nanocode_sync::future::{self, Either};
use nanocode_sync::{FutureExt as _, mpsc, oneshot};
use nanocode_trace::Instrument as _;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
#[cfg(not(target_family = "wasm"))]
#[doc(hidden)]
pub type Work<R> = Pin<Box<dyn Future<Output = R> + Send>>;
#[cfg(target_family = "wasm")]
#[doc(hidden)]
pub type Work<R> = Pin<Box<dyn Future<Output = R>>>;
type Admitted = Box<dyn FnOnce() -> Work<()> + Send>;
type Persisted = Box<dyn FnOnce(u64) -> Work<bool> + Send>;
type Reply<R> = oneshot::Sender<std::thread::Result<R>>;
#[doc(hidden)]
pub struct Session {
    admissions: mpsc::UnboundedSender<Admitted>,
    persists: mpsc::UnboundedSender<Persisted>,
    revision: Arc<AtomicU64>,
}
struct Lane<J, R> {
    rx: mpsc::UnboundedReceiver<J>,
    closed: bool,
    active: Option<Work<R>>,
}
impl<J, R> Lane<J, R> {
    fn new(rx: mpsc::UnboundedReceiver<J>) -> Self {
        Self {
            rx,
            closed: false,
            active: None,
        }
    }
    fn poll_step(&mut self, cx: &mut Context<'_>, start: impl FnOnce(J) -> Work<R>) -> Option<R> {
        if self.active.is_none() && !self.closed {
            match self.rx.poll_recv(cx) {
                Poll::Ready(Some(job)) => self.active = Some(start(job)),
                Poll::Ready(None) => self.closed = true,
                Poll::Pending => {}
            }
        }
        let Poll::Ready(out) = self.active.as_mut()?.as_mut().poll(cx) else {
            return None;
        };
        self.active = None;
        Some(out)
    }
    fn done(&self) -> bool {
        self.closed && self.active.is_none()
    }
}
struct Lanes {
    admissions: Lane<Admitted, ()>,
    persists: Lane<Persisted, bool>,
    revision: u64,
    published: Arc<AtomicU64>,
}
impl Lanes {
    fn poll_lanes(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        loop {
            let admitted = self.admissions.poll_step(cx, |job| job()).is_some();
            let rev = self.revision;
            let persisted = self.persists.poll_step(cx, |job| job(rev));
            if let Some(ran) = persisted {
                if ran {
                    self.revision = self
                        .revision
                        .checked_add(1)
                        .expect("a session boundary revision never wraps");
                    self.published.store(self.revision, Ordering::Release);
                }
            }
            if admitted || persisted.is_some() {
                continue;
            }
            return if self.admissions.done() && self.persists.done() {
                Poll::Ready(())
            } else {
                Poll::Pending
            };
        }
    }
}
async fn serve(mut lanes: Lanes) {
    std::future::poll_fn(|cx| lanes.poll_lanes(cx)).await;
}
#[cfg(not(target_family = "wasm"))]
fn start(lanes: Lanes) -> Result<()> {
    nanocode_platform::Handle::try_current()
        .map_err(|error| NanocodeError::InvalidRequest(error.to_string()))?
        .spawn(serve(lanes));
    Ok(())
}
#[cfg(target_family = "wasm")]
fn start(lanes: Lanes) -> Result<()> {
    nanocode_platform::spawn_local(serve(lanes));
    Ok(())
}
async fn answered<R>(sent: bool, replied: oneshot::Receiver<std::thread::Result<R>>) -> Result<R> {
    if !sent {
        return Err(NanocodeError::AgentStopped);
    }
    match replied.await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(panic)) => std::panic::resume_unwind(panic),
        Err(_) => Err(NanocodeError::AgentStopped),
    }
}
async fn served<R>(mut reply: Reply<R>, work: Work<R>, answering: impl FnOnce()) -> bool {
    let work = AssertUnwindSafe(work).catch_unwind();
    let Either::Left((output, _)) = future::select(Box::pin(work), Box::pin(reply.closed())).await
    else {
        return false;
    };
    answering();
    drop(reply.send(output));
    true
}
impl Session {
    #[doc(hidden)]
    pub fn spawn() -> Result<Self> {
        let (admissions, admitted) = mpsc::unbounded_channel();
        let (persists, persisted) = mpsc::unbounded_channel();
        let revision = Arc::new(AtomicU64::new(0));
        start(Lanes {
            admissions: Lane::new(admitted),
            persists: Lane::new(persisted),
            revision: 0,
            published: Arc::clone(&revision),
        })?;
        Ok(Self {
            admissions,
            persists,
            revision,
        })
    }
    #[doc(hidden)]
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }
    #[doc(hidden)]
    pub fn admit<R, F>(&self, work: F) -> impl Future<Output = Result<R>> + MaybeSend + use<R, F>
    where
        R: Send + 'static,
        F: FnOnce() -> Work<R> + Send + 'static,
    {
        let span = nanocode_trace::Span::current();
        let (reply, replied) = oneshot::channel();
        let job: Admitted = Box::new(move || {
            Box::pin(
                async move {
                    if !reply.is_closed() {
                        served(reply, work(), || {}).await;
                    }
                }
                .instrument(span),
            )
        });
        answered(self.admissions.send(job).is_ok(), replied)
    }
    #[doc(hidden)]
    pub fn persist<R, F>(&self, work: F) -> impl Future<Output = Result<R>> + MaybeSend + use<R, F>
    where
        R: Send + 'static,
        F: FnOnce() -> Work<R> + Send + 'static,
    {
        let persisted = self.persisted(None, work);
        async move {
            Ok(persisted
                .await?
                .expect("an unconditional persistence command always runs"))
        }
    }
    #[doc(hidden)]
    pub fn persist_at<R, F>(
        &self,
        seen: u64,
        work: F,
    ) -> impl Future<Output = Result<Option<R>>> + MaybeSend + use<R, F>
    where
        R: Send + 'static,
        F: FnOnce() -> Work<R> + Send + 'static,
    {
        self.persisted(Some(seen), work)
    }
    fn persisted<R, F>(
        &self,
        seen: Option<u64>,
        work: F,
    ) -> impl Future<Output = Result<Option<R>>> + MaybeSend + use<R, F>
    where
        R: Send + 'static,
        F: FnOnce() -> Work<R> + Send + 'static,
    {
        let span = nanocode_trace::Span::current();
        let published = Arc::clone(&self.revision);
        let (reply, replied) = oneshot::channel();
        let job: Persisted = Box::new(move |revision| {
            Box::pin(
                async move {
                    if reply.is_closed() {
                        return false;
                    }
                    if seen.is_some_and(|seen| seen != revision)
                        && !mutated(Mutation::PersistIgnoresRevision)
                    {
                        drop(reply.send(Ok(None)));
                        return false;
                    }
                    let next = revision
                        .checked_add(1)
                        .expect("a session boundary revision never wraps");
                    let work = Box::pin(async move { Some(work().await) });
                    let ran =
                        served(reply, work, || published.store(next, Ordering::Release)).await;
                    ran || !mutated(Mutation::AbandonedPersistKeepsRevision)
                }
                .instrument(span),
            )
        });
        let sent = if mutated(Mutation::PersistenceOnAdmissionLane) {
            let current = Arc::clone(&self.revision);
            let queued: Admitted = Box::new(move || {
                Box::pin(async move {
                    job(current.load(Ordering::Acquire)).await;
                })
            });
            self.admissions.send(queued).is_ok()
        } else {
            self.persists.send(job).is_ok()
        };
        answered(sent, replied)
    }
}
