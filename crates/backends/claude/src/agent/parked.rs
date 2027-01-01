use super::*;
use crate::{ClaudeStream, PreparedWire};
use Ordering::SeqCst;
use nanocode_agent_core::backend::ParkedCall;
use nanocode_sync::{
    Signal,
    future::{AbortHandle, Abortable},
};

const OPENING: u8 = 0;
const STREAMING: u8 = 1;
const REFUSED: u8 = 2;
const ENDED: u8 = 3;
const FAILED: u8 = 4;
const RUNNING: u8 = 0;
const PARKED: u8 = 1;
const CLAIMED: u8 = 2;

async fn wait_on<T>(notify: &Notify, mut check: impl FnMut() -> Option<T>) -> T {
    loop {
        let mut n = std::pin::pin!(notify.notified());
        n.as_mut().enable();
        if let Some(v) = check() {
            return v;
        }
        n.await;
    }
}
#[derive(PartialEq, Eq)]
pub(super) struct Key {
    pub(super) operation: String,
    pub(super) step: String,
    pub(super) request: Box<str>,
}
pub(super) struct ModelCall {
    key: Key,
    events: Atom<nanocode_sync::Vector<StreamEvent>>,
    phase: AtomicU8,
    failure: Slot<ClaudeError>,
    changed: Notify,
    done: Signal,
    abort: AbortHandle,
}
impl ModelCall {
    pub(super) fn start(
        client: ClaudeClient,
        wire: PreparedWire,
        key: Key,
        span: nanocode_trace::Span,
    ) -> Arc<Self> {
        let (abort, reg) = AbortHandle::new_pair();
        let call = Arc::new(Self {
            key,
            events: Atom::default(),
            phase: AtomicU8::new(OPENING),
            failure: Slot::default(),
            changed: Notify::new(),
            done: Signal::new(),
            abort,
        });
        let run = Arc::clone(&call);
        let recv = async move {
            let opened = Box::pin(client.stream_prepared(&wire)).await;
            drop((client, wire));
            let mut stream = match opened {
                Ok(s) => s,
                Err(e) => return run.end(REFUSED, Some(e)),
            };
            run.phase.store(STREAMING, SeqCst);
            run.changed.notify_waiters();
            while let Some(item) = stream.next().await {
                match item {
                    Ok(ev) => {
                        run.events.update(|es| es.push_back(ev.clone()));
                        run.changed.notify_waiters();
                    }
                    Err(e) => return run.end(FAILED, Some(e)),
                }
            }
            run.end(ENDED, None);
        };
        spawn_task(Box::pin(async move {
            let _ = Abortable::new(recv.instrument(span), reg).await;
        }));
        call
    }
    fn end(&self, phase: u8, error: Option<ClaudeError>) {
        if let Some(error) = error {
            self.failure.put(error);
        }
        self.phase.store(phase, SeqCst);
        self.changed.notify_waiters();
        self.done.fire();
    }
    fn take_err(&self) -> ClaudeError {
        self.failure.take().unwrap_or(ClaudeError::IncompleteStream)
    }
    pub(super) async fn opened(&self) -> std::result::Result<(), ClaudeError> {
        wait_on(&self.changed, || match self.phase.load(SeqCst) {
            OPENING => None,
            REFUSED => Some(Err(self.take_err())),
            _ => Some(Ok(())),
        })
        .await
    }
    pub(super) fn stream(self: &Arc<Self>) -> ClaudeStream {
        let init = (Arc::clone(self), 0_usize);
        Box::pin(nanocode_sync::stream::unfold(
            init,
            |(call, read)| async move {
                let next = wait_on(&call.changed, || {
                    let phase = call.phase.load(SeqCst);
                    if let Some(ev) = call.events.read(|es| es.get(read).cloned()) {
                        return Some(Some(Ok(ev)));
                    }
                    match phase {
                        ENDED => Some(None),
                        FAILED => Some(Some(Err(call.take_err()))),
                        _ => None,
                    }
                })
                .await?;
                let r = read + usize::from(next.is_ok());
                Some((next, (call, r)))
            },
        ))
    }
}
pub(super) struct Flight(pub(super) Arc<ModelCall>);
impl Drop for Flight {
    fn drop(&mut self) {
        self.0.abort.abort();
    }
}
impl ParkedCall for Flight {
    fn finished(&self) -> BackendFuture<()> {
        let call = Arc::clone(&self.0);
        Box::pin(async move { call.done.wait().await })
    }
    fn into_any(self: Arc<Self>) -> Arc<dyn std::any::Any + Send + Sync> {
        self
    }
}
#[derive(Default)]
pub(super) struct Parking {
    enabled: AtomicBool,
    state: AtomicU8,
    entries: AtomicU64,
    entered: Notify,
    flight: Slot<Arc<Flight>>,
    adopted: Slot<Arc<Flight>>,
}
pub(super) struct Parked<'a>(&'a Parking);
impl Parked<'_> {
    pub(super) fn leave(self) -> bool {
        self.0.leave()
    }
}
impl Drop for Parked<'_> {
    fn drop(&mut self) {
        self.0.leave();
    }
}
impl Parking {
    fn cas(&self, from: u8, to: u8) -> bool {
        self.state
            .compare_exchange(from, to, SeqCst, SeqCst)
            .is_ok()
    }
    pub(super) fn set(&self, enabled: bool) {
        self.enabled.store(enabled, SeqCst);
    }
    pub(super) fn enabled(&self) -> bool {
        self.enabled.load(SeqCst)
    }
    pub(super) fn enter(
        &self,
        key: Key,
        start: impl FnOnce(Key) -> Arc<ModelCall>,
    ) -> Option<(Arc<ModelCall>, Parked<'_>)> {
        let flight = match self.adopted.take() {
            Some(f) if f.0.key == key => f,
            Some(_) => {
                self.set(false);
                return None;
            }
            None => Arc::new(Flight(start(key))),
        };
        let call = Arc::clone(&flight.0);
        self.flight.put(flight);
        self.state.store(PARKED, SeqCst);
        self.entries.fetch_add(1, SeqCst);
        self.entered.notify_waiters();
        Some((call, Parked(self)))
    }
    fn leave(&self) -> bool {
        if self.cas(PARKED, RUNNING) {
            drop(self.flight.take());
        }
        self.state.load(SeqCst) != CLAIMED
    }
    pub(super) fn claim(&self) -> Option<Arc<Flight>> {
        self.cas(PARKED, CLAIMED)
            .then(|| self.flight.take())
            .flatten()
    }
    pub(super) fn adopt(&self, call: Arc<dyn ParkedCall>) {
        if let Ok(flight) = call.into_any().downcast::<Flight>() {
            self.adopted.put(flight);
            self.set(true);
        }
    }
    pub(super) async fn parked(&self, after: u64) -> u64 {
        wait_on(&self.entered, || {
            let entries = self.entries.load(SeqCst);
            (entries > after && self.state.load(SeqCst) == PARKED).then_some(entries)
        })
        .await
    }
}
