use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    future::poll_fn,
    pin::pin,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::Poll,
    time::Duration,
};

use nanocode_platform::{Instant, now, sleep};
use nanocode_sync::{
    Atom, FutureExt, Map, Signal, Slot, StreamExt,
    future::{AbortHandle, Abortable, Either, select},
    mpsc, oneshot,
    stream::FuturesUnordered,
};
use nanocode_tool_contracts::{ToolOutput, ToolReceipt};
use serde::Deserialize;
use serde_json::{Value, value::RawValue};

use super::{
    Answers, HAND_RESTARTED, LOCAL_TOOLS_UNKNOWN, NOT_RECEIVED, REQUEST_IN_USE, ReceivedCalls,
    RemoteCodeModeHost, RemoteContext, RemoteFrame as Frame, RemoteOperation as Op,
    RemoteTransport, answer_key, asked_key, compact::output_from_raw, encode_output,
    hand::fit_images, local_tools_key, output_from_wire, oversized,
};
use crate::{
    Tool, ToolDefinition, ToolInput,
    code_mode_spec::{DEFAULT_YIELD, source_yielding, wait_yielding},
    embedded::{
        CodeModeExecution, CodeModeHostError as HostError, CodeModeObserver, HandCalls, HostFuture,
        nested_tool_input,
    },
    sim::{Mutation, mutated},
};

pub const PEER_CLOSED: &str = "runner disconnected";
pub const LOCAL_CLOSED: &str = "remote connection closed";

const RESTART_UNSENT: &str = "the hand restarted before the operation was dispatched";
const ACK_DELAY: Duration = Duration::from_millis(10);
const MAX_AWAIT_EXTEND_MS: u64 = 600_000;
const FALLBACK_BASH_TIMEOUT_MS: u64 = MAX_AWAIT_EXTEND_MS;

pub type ResumedReply = HostFuture<'static, Result<Option<Value>, HostError>>;
pub type CallReply = HostFuture<'static, Result<Value, HostError>>;
pub type RemoteReply = Result<Option<Value>, String>;

pub struct RemoteRequest {
    pub id: u64,
    pub session_id: String,
    pub call_id: String,
    pub turn_id: Option<String>,
}

pub struct Carried {
    pub host: usize,
    pub statements: Vec<(&'static str, Vec<String>)>,
}

pub trait RemoteBarrier: Send + Sync + 'static {
    fn settle(&self) -> HostFuture<'_, Result<(), String>>;
    fn carry(&self, carried: Carried) -> HostFuture<'_, Result<bool, String>>;
    fn ride(&self, _carried: Carried) -> HostFuture<'static, bool> {
        Box::pin(async { false })
    }
}

pub trait RemoteLedger: Send + Sync + 'static {
    fn sent(&self, request: RemoteRequest) -> HostFuture<'_, Result<(), String>>;
    fn sent_after<'a>(
        &'a self,
        request: RemoteRequest,
        barrier: &'a dyn RemoteBarrier,
    ) -> HostFuture<'a, Result<(), String>> {
        Box::pin(async move {
            barrier.settle().await?;
            self.sent(request).await
        })
    }
    fn replied<'a>(&'a self, id: u64, reply: &'a RemoteReply)
    -> HostFuture<'a, Result<(), String>>;
    fn rider(&self, _id: u64, _reply: &RemoteReply) -> Option<Carried> {
        None
    }
    fn rode(&self) {}
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RemoteDelivery {
    Durable,
    Immediate,
}

use RemoteDelivery as Delivery;

pub trait RemoteLink: Send + Sync + 'static {
    fn supports_tool_selection(&self) -> bool {
        false
    }
    fn caches_local_tools(&self) -> bool {
        false
    }
    fn send(&self, frames: Vec<Frame>, delivery: Delivery)
    -> HostFuture<'_, Result<(), HostError>>;
    fn send_encoded(
        &self,
        frames: Vec<(Frame, Option<String>)>,
        delivery: Delivery,
    ) -> HostFuture<'_, Result<(), HostError>> {
        self.send(frames.into_iter().map(|(f, _)| f).collect(), delivery)
    }
    fn receive(&self) -> HostFuture<'_, Result<Vec<Frame>, HostError>>;
    fn receive_raw(&self) -> Option<HostFuture<'_, Result<Vec<String>, HostError>>> {
        None
    }
    fn close<'a>(&'a self, reason: &'a str) -> HostFuture<'a, ()>;
    fn changed(&self) {}
    fn max_frame_bytes(&self) -> Option<usize> {
        None
    }
    fn resumes(&self) -> Option<String> {
        None
    }
}

#[derive(Default)]
struct Observer {
    attached: AtomicBool,
    current: Slot<Box<dyn CodeModeObserver>>,
}

impl Observer {
    fn attach(&self, observer: Box<dyn CodeModeObserver>) {
        self.current.put(observer);
        self.attached.store(true, Ordering::SeqCst);
    }

    fn deliver(
        &self,
        update: Value,
        answers: &Arc<Answers>,
        session_id: &str,
    ) -> Result<(), HostError> {
        let Some(mut obs) = self.current.take() else {
            return Ok(());
        };
        let res = ReceivedCalls::default()
            .answered(Arc::clone(answers), session_id)
            .deliver(Some(obs.as_mut()), update);
        if let Some(newer) = self.current.put(obs) {
            self.current.put(newer);
        }
        res
    }
}

#[derive(Clone)]
struct CallbackState {
    tools: Vec<Arc<dyn Tool>>,
    context: RemoteContext,
    generation: u64,
    observer: Arc<Observer>,
}

#[derive(Clone)]
enum Adoption {
    Awaited(Arc<Signal>),
    Held {
        tools: Vec<Arc<dyn Tool>>,
        context: RemoteContext,
    },
}

#[derive(Clone, Default)]
struct CellReceipts {
    receipts: Vec<(String, Arc<dyn ToolReceipt>)>,
    truncated: bool,
}

type Sending<'a> = (HostFuture<'a, Result<(), HostError>>, Vec<u64>, Vec<u64>);
type Encoded = (Frame, Option<String>);
type Waiters = HashMap<u64, Waiter>;
type RepliesRx = mpsc::UnboundedReceiver<(Inbound, bool)>;

#[derive(Clone)]
struct Answered {
    session_id: String,
    result: Result<Value, String>,
    text: Option<String>,
    delivery: Delivery,
}

enum Inbound {
    Frame(Frame),
    RawReply(u64, Result<Option<Box<RawValue>>, String>),
}

impl Inbound {
    fn into_reply(self) -> Option<Result<RemoteReply, HostError>> {
        match self {
            Self::Frame(Frame::Reply { result, .. }) => Some(Ok(result)),
            Self::RawReply(_, result) => Some(raw_to_remote_reply(result)),
            Self::Frame(_) => None,
        }
    }
}

#[derive(Deserialize)]
struct RawReplyEnvelope {
    id: u64,
    result: Result<Option<Box<RawValue>>, String>,
}

fn decode_inbound(text: &str, max_frame_bytes: usize) -> Result<Inbound, HostError> {
    if text.len() > max_frame_bytes {
        return Err(oversized(text.len(), max_frame_bytes));
    }
    if text.starts_with("{\"type\":\"reply\",")
        && let Ok(env) = serde_json::from_str::<RawReplyEnvelope>(text)
    {
        return Ok(Inbound::RawReply(env.id, env.result));
    }
    Ok(Inbound::Frame(Frame::decode(text, max_frame_bytes)?))
}

fn raw_to_remote_reply(
    result: Result<Option<Box<RawValue>>, String>,
) -> Result<RemoteReply, HostError> {
    match result {
        Ok(Some(raw)) => Ok(Ok(Some(serde_json::from_str(raw.get()).map_err(error)?))),
        Ok(None) => Ok(Ok(None)),
        Err(msg) => Ok(Err(msg)),
    }
}

#[derive(Clone)]
struct Waiter {
    replies: mpsc::UnboundedSender<(Inbound, bool)>,
    written: Arc<AtomicBool>,
}

enum Outgoing {
    Send {
        frames: Vec<Encoded>,
        delivery: Delivery,
        waiters: Vec<(u64, Waiter)>,
        idle: bool,
    },
    Forget(u64),
    Probe(u64),
    Boundary(Frame),
}

impl Outgoing {
    fn frames(frames: Vec<Frame>, delivery: Delivery) -> Self {
        Self::Send {
            frames: frames.into_iter().map(|f| (f, None)).collect(),
            delivery,
            idle: false,
            waiters: Vec::new(),
        }
    }
}

fn waiter(written: bool) -> (Waiter, RepliesRx) {
    let (replies, rx) = mpsc::unbounded_channel();
    (
        Waiter {
            replies,
            written: Arc::new(AtomicBool::new(written)),
        },
        rx,
    )
}

fn works(op: &Op) -> Option<&str> {
    match op {
        Op::Execute { context, .. } | Op::Wait { context, .. } | Op::Call { context, .. } => {
            Some(&context.session_id)
        }
        _ => None,
    }
}

fn scoped(op: &Op) -> Option<&str> {
    works(op).or(match op {
        Op::DetachTurn { session_id }
        | Op::CancelTurn { session_id, .. }
        | Op::Cancel { session_id }
        | Op::CancelCall { session_id, .. }
        | Op::BeginTurn { session_id }
        | Op::Preempt { session_id }
        | Op::SettlePreempt { session_id }
        | Op::EndTurn { session_id, .. }
        | Op::Notices { session_id, .. } => Some(session_id),
        _ => None,
    })
}

const fn boundary(op: &Op) -> bool {
    matches!(op, Op::BeginTurn { .. } | Op::SettlePreempt { .. })
}

fn stops(op: &Op) -> Option<&str> {
    match op {
        Op::Cancel { session_id }
        | Op::CancelTurn {
            session_id,
            turn_id: None,
        } => Some(session_id),
        _ => None,
    }
}

fn hold(boundaries: &mut HashMap<String, Vec<Frame>>, frame: Frame) {
    let Frame::Request { operation, .. } = &frame else {
        return;
    };
    let Some(session) = scoped(operation) else {
        return;
    };
    let kind = std::mem::discriminant(operation);
    let held = boundaries.entry(session.to_owned()).or_default();
    held.retain(|k| !matches!(k, Frame::Request { operation, .. } if std::mem::discriminant(operation) == kind));
    held.push(frame);
}

fn quiet(
    quiet: &mut HashSet<String>,
    cancelling: &mut HashMap<u64, String>,
    frames: Vec<Encoded>,
    skipped: &mut Vec<u64>,
) -> Vec<Encoded> {
    frames
        .into_iter()
        .filter(|(frame, _)| {
            let Frame::Request { id, operation, .. } = frame else {
                return true;
            };
            let Some(session) = scoped(operation).filter(|_| !boundary(operation)) else {
                return true;
            };
            let turn = matches!(operation, Op::CancelTurn { turn_id: None, .. });
            if turn && quiet.contains(session) {
                skipped.push(*id);
                return false;
            }
            quiet.remove(session);
            cancelling.retain(|_, c| c != session);
            if turn || matches!(operation, Op::Cancel { .. }) {
                cancelling.insert(*id, session.to_owned());
            }
            true
        })
        .collect()
}

fn release(boundaries: &mut HashMap<String, Vec<Frame>>, frames: Vec<Encoded>) -> Vec<Encoded> {
    if boundaries.is_empty() {
        return frames;
    }
    let mut released = Vec::with_capacity(frames.len());
    for (frame, key) in frames {
        if let Frame::Request { operation, .. } = &frame
            && let Some(session) = scoped(operation)
            && let Some(held) = boundaries.remove(session)
        {
            released.extend(held.into_iter().map(|h| (h, None)));
        }
        released.push((frame, key));
    }
    released
}

fn send_raw_replies(ids: &[u64], pending: &mut Waiters, msg: Option<&str>) {
    for &id in ids {
        if let Some(w) = pending.remove(&id) {
            let res = match msg {
                Some(m) => Err(m.to_owned()),
                None => Ok(None),
            };
            let _ = w.replies.send((Inbound::RawReply(id, res), false));
        }
    }
}

fn mark_written(pending: &Waiters, ids: &[u64]) {
    for id in ids {
        if let Some(w) = pending.get(id) {
            w.written.store(true, Ordering::SeqCst);
        }
    }
}

struct Client {
    outgoing: mpsc::UnboundedSender<Outgoing>,
    callbacks: Atom<Map<(String, String), CallbackState>>,
    adoptions: Atom<Map<String, Adoption>>,
    receipts: Atom<Map<(String, String), Arc<Atom<CellReceipts>>>>,
    answers: Arc<Answers>,
    running: Atom<Map<u64, (String, AbortHandle)>>,
    next: AtomicU64,
    turns: Atom<Map<String, u64>>,
    operation_timeout: Option<Duration>,
    failure: Atom<Option<String>>,
    hands: Atom<Option<Arc<dyn HandCalls>>>,
    max_frame_bytes: Option<usize>,
    resumable: bool,
    settles: bool,
    tool_selection: bool,
    caches_local_tools: bool,
    local_tools_keyed: Atom<Option<(Vec<ToolDefinition>, String)>>,
    ledger: Option<Arc<dyn RemoteLedger>>,
    unacked: Atom<Map<u64, ()>>,
    served: Atom<Map<u64, Arc<Answered>>>,
    _stop: oneshot::Sender<()>,
}

#[derive(Clone)]
pub struct RemoteClient {
    client: Arc<Client>,
}

#[derive(Clone)]
pub struct RemoteActivity(Weak<Client>);

fn error(v: impl std::fmt::Display) -> HostError {
    HostError::new(v.to_string())
}

fn replied(msg: String) -> HostError {
    if matches!(msg.as_str(), NOT_RECEIVED | REQUEST_IN_USE | RESTART_UNSENT) {
        HostError::unsent(msg)
    } else {
        HostError::new(msg)
    }
}

struct Resumed(Weak<Client>, u64);

impl Drop for Resumed {
    fn drop(&mut self) {
        if let Some(c) = self.0.upgrade() {
            let _ = c.outgoing.send(Outgoing::Forget(self.1));
        }
    }
}

fn executed(result: RemoteReply) -> Result<RemoteReply, HostError> {
    match result {
        Ok(Some(mut v)) => {
            ReceivedCalls::default().execution(&mut v)?;
            Ok(Ok(Some(v)))
        }
        other => Ok(other),
    }
}

fn orphaned(client: Weak<Client>, id: u64, mut replies: RepliesRx) -> HostFuture<'static, ()> {
    Box::pin(async move {
        while let Some((inbound, from_hand)) = replies.recv().await {
            let Some(result) = inbound.into_reply() else {
                continue;
            };
            if from_hand
                && let Ok(res) = result.and_then(executed)
                && let Some(c) = client.upgrade()
            {
                c.settle_reply_behind(id, &res, None);
            }
            return;
        }
    })
}

fn resumed(client: Weak<Client>, id: u64, mut replies: RepliesRx) -> ResumedReply {
    Box::pin(async move {
        let _resumed = Resumed(Weak::clone(&client), id);
        while let Some((inbound, from_hand)) = replies.recv().await {
            if matches!(inbound, Inbound::Frame(Frame::Update { .. })) {
                continue;
            }
            let Some(result) = inbound.into_reply() else {
                return Err(error("unexpected operation reply"));
            };
            let result = executed(result?)?;
            if from_hand && let Some(c) = client.upgrade() {
                c.settle_reply_behind(id, &result, None);
            }
            return result.map_err(replied);
        }
        Err(error(
            "remote reply channel closed; operation outcome unknown",
        ))
    })
}

async fn adopted(
    client: &Weak<Client>,
    session_id: &str,
    name: &str,
) -> Option<(Option<Arc<dyn Tool>>, RemoteContext)> {
    let timeout = client.upgrade()?.operation_timeout;
    let held = async {
        loop {
            match client.upgrade()?.adoption(session_id) {
                Adoption::Held { tools, context } => {
                    return Some((
                        tools.into_iter().find(|t| t.definition().name() == name),
                        context,
                    ));
                }
                Adoption::Awaited(sig) => sig.wait().await,
            }
        }
    };
    let Some(t) = timeout else {
        return held.await;
    };
    match select(pin!(held), pin!(sleep(t))).await {
        Either::Left((h, _)) => h,
        Either::Right(_) => None,
    }
}

fn origin(call_id: &str) -> &str {
    call_id.rsplit_once("/code-").map_or(call_id, |(o, _)| o)
}

fn fits(frame: &Frame, max_frame_bytes: Option<usize>) -> Result<Option<String>, HostError> {
    max_frame_bytes.map(|l| frame.encode(l)).transpose()
}

const fn delivery(op: &Op) -> Delivery {
    match op {
        Op::Execute { .. } | Op::Cancel { .. } => Delivery::Durable,
        _ => Delivery::Immediate,
    }
}

fn yield_value_ms(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| {
        v.as_f64()
            .filter(|n| n.is_finite() && *n >= 0.0)
            .map(|n| n.round().min(u64::MAX as f64) as u64)
    })
}

fn bash_timeout_ms(input: &Value) -> Option<u64> {
    match input.get("timeout") {
        None => Some(FALLBACK_BASH_TIMEOUT_MS),
        Some(t) => Some(yield_value_ms(t).filter(|s| *s > 0)?.saturating_mul(1_000)),
    }
}

fn requested_yield(op: &Op) -> (Duration, bool) {
    match op {
        Op::Call {
            run_time_ms: Some(ms),
            ..
        }
        | Op::Notices {
            yield_time_ms: ms, ..
        } => {
            return (Duration::from_millis(*ms), false);
        }
        _ => {}
    }
    let requested = match op {
        Op::Execute { source, .. } => source
            .lines()
            .next()
            .and_then(|l| l.trim_start().strip_prefix("// @exec:"))
            .and_then(|p| serde_json::from_str::<Value>(p).ok()),
        Op::Wait { input, .. } => serde_json::from_str::<Value>(input).ok(),
        Op::Call { input, .. } => Some(input.clone()),
        _ => None,
    };
    if matches!(op, Op::Wait { .. })
        && requested
            .as_ref()
            .and_then(|v| v.get("terminate")?.as_bool())
            == Some(true)
    {
        return (Duration::ZERO, false);
    }
    if let Op::Call {
        name,
        input,
        context,
        ..
    } = op
    {
        if name == "exec_command" || name == "write_stdin" {
            let explicit = input.get("yield_time_ms").and_then(yield_value_ms);
            if let Some(ms) = match (explicit, context.tool_settings.min_wait_ms) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            } {
                return (Duration::from_millis(ms.min(MAX_AWAIT_EXTEND_MS)), false);
            }
        } else if name == "bash" {
            let ms = bash_timeout_ms(input).unwrap_or(FALLBACK_BASH_TIMEOUT_MS);
            return (Duration::from_millis(ms), false);
        }
    }
    if let Some(ms) = requested
        .as_ref()
        .and_then(|v| v.get("yield_time_ms"))
        .and_then(yield_value_ms)
    {
        return (Duration::from_millis(ms), false);
    }
    if matches!(op, Op::Execute { .. } | Op::Wait { .. }) {
        return (DEFAULT_YIELD, true);
    }
    (Duration::ZERO, false)
}

fn fallback_bash_extend_ms(update: &Value) -> Option<u64> {
    if update.get("completed").is_some() || update.get("notification").is_some() {
        return None;
    }
    let (name, input) = (update.get("name")?.as_str()?, update.get("input")?);
    match name {
        "Bash" if input.get("run_in_background").and_then(Value::as_bool) != Some(true) => {
            Some(match input.get("timeout") {
                None => FALLBACK_BASH_TIMEOUT_MS,
                Some(t) => yield_value_ms(t)
                    .filter(|m| *m > 0)?
                    .min(MAX_AWAIT_EXTEND_MS),
            })
        }
        "bash" => bash_timeout_ms(input),
        "exec_command" | "write_stdin" => Some(
            input
                .get("yield_time_ms")
                .and_then(yield_value_ms)
                .filter(|m| *m > 0)?
                .min(MAX_AWAIT_EXTEND_MS),
        ),
        _ => None,
    }
}

fn extend_deadline(deadline: &mut Option<Instant>, timeout: Option<Duration>, extra: Duration) {
    if let Some(t) = timeout
        && let Some(cand) = now().checked_add(t.saturating_add(extra))
    {
        *deadline = Some(deadline.map_or(cand, |cur| cur.max(cand)));
    }
}

async fn recv_within(
    replies: &mut RepliesRx,
    deadline: Option<Instant>,
    elapsed: &str,
) -> Result<Option<(Inbound, bool)>, HostError> {
    let Some(until) = deadline else {
        return Ok(replies.recv().await);
    };
    let Some(rem) = until.checked_duration_since(now()) else {
        return Err(error(elapsed));
    };
    match select(pin!(replies.recv()), pin!(sleep(rem))).await {
        Either::Left((f, _)) => Ok(f),
        Either::Right(_) => Err(error(elapsed)),
    }
}

impl RemoteActivity {
    #[must_use]
    pub fn is_alive(&self) -> bool {
        self.0.strong_count() > 0
    }

    #[must_use]
    pub fn busy(&self) -> bool {
        self.0.upgrade().is_some_and(|c| {
            !c.running.read(Map::is_empty)
                || c.callbacks.read(|cb| {
                    cb.values()
                        .any(|s| s.observer.attached.load(Ordering::SeqCst))
                })
        })
    }
}

impl RemoteClient {
    pub fn new(
        link: impl RemoteLink,
        operation_timeout: Option<Duration>,
    ) -> (Self, HostFuture<'static, String>) {
        let (client, driver, _) = Self::open(link, operation_timeout, Vec::new(), false, None);
        (client, driver)
    }

    pub fn resuming(
        link: impl RemoteLink,
        operation_timeout: Option<Duration>,
        pending: Vec<u64>,
    ) -> (Self, HostFuture<'static, String>, Vec<(u64, ResumedReply)>) {
        Self::open(link, operation_timeout, pending, true, None)
    }

    pub fn durable(
        link: impl RemoteLink,
        operation_timeout: Option<Duration>,
        pending: Vec<u64>,
        ledger: Arc<dyn RemoteLedger>,
    ) -> (Self, HostFuture<'static, String>, Vec<(u64, ResumedReply)>) {
        Self::open(link, operation_timeout, pending, true, Some(ledger))
    }

    fn open(
        link: impl RemoteLink,
        operation_timeout: Option<Duration>,
        pending: Vec<u64>,
        settles: bool,
        ledger: Option<Arc<dyn RemoteLedger>>,
    ) -> (Self, HostFuture<'static, String>, Vec<(u64, ResumedReply)>) {
        let (outgoing, frames) = mpsc::unbounded_channel();
        let (stop, stopped) = oneshot::channel();
        let (max_frame_bytes, resumes, tool_selection, caches_local_tools) = (
            link.max_frame_bytes(),
            link.resumes(),
            link.supports_tool_selection(),
            link.caches_local_tools(),
        );
        let (mut waiters, mut receivers) = (HashMap::new(), Vec::new());
        if resumes.is_some() {
            for &id in &pending {
                let (w, rx) = waiter(true);
                waiters.insert(id, w);
                receivers.push((id, rx));
            }
            let _ = outgoing.send(Outgoing::frames(
                vec![Frame::Resume { pending }],
                Delivery::Immediate,
            ));
        } else {
            for id in pending {
                let (w, rx) = waiter(false);
                let _ = w
                    .replies
                    .send((Inbound::RawReply(id, Err(HAND_RESTARTED.into())), false));
                receivers.push((id, rx));
            }
            let _ = outgoing.send(Outgoing::frames(
                vec![Frame::Ack { ids: Vec::new() }],
                Delivery::Immediate,
            ));
        }
        let client = Arc::new(Client {
            outgoing,
            callbacks: Atom::default(),
            adoptions: Atom::default(),
            receipts: Atom::default(),
            answers: Arc::default(),
            running: Atom::default(),
            next: AtomicU64::new(nanocode_platform::uuid_v4().as_u64_pair().0 >> 12),
            turns: Atom::default(),
            operation_timeout,
            failure: Atom::default(),
            hands: Atom::default(),
            max_frame_bytes,
            resumable: resumes.is_some(),
            settles,
            tool_selection,
            caches_local_tools,
            local_tools_keyed: Atom::default(),
            ledger,
            unacked: Atom::default(),
            served: Atom::default(),
            _stop: stop,
        });
        let resumed = receivers
            .into_iter()
            .map(|(id, rx)| (id, resumed(Arc::downgrade(&client), id, rx)))
            .collect();
        let driver = Box::pin(drive(
            Arc::downgrade(&client),
            link,
            resumes,
            frames,
            stopped,
            waiters,
        ));
        (Self { client }, driver, resumed)
    }

    pub fn probe(&self, id: u64) -> Result<(), HostError> {
        self.client
            .outgoing
            .send(Outgoing::Probe(id))
            .map_err(error)
    }

    pub fn ack(&self, ids: Vec<u64>) -> Result<(), HostError> {
        self.client
            .outgoing
            .send(Outgoing::frames(
                vec![Frame::Ack { ids }],
                Delivery::Immediate,
            ))
            .map_err(error)
    }

    #[must_use]
    pub fn activity(&self) -> RemoteActivity {
        RemoteActivity(Arc::downgrade(&self.client))
    }

    #[must_use]
    pub fn failure(&self) -> Option<String> {
        Option::clone(&self.client.failure.get())
    }

    #[must_use]
    pub fn into_host(self, definitions: Vec<ToolDefinition>) -> RemoteCodeModeHost {
        RemoteCodeModeHost::new(self, definitions)
    }

    pub fn calls(&self, calls: Vec<(u64, Op)>) -> Vec<CallReply> {
        if self.client.ledger.is_some() {
            return calls
                .into_iter()
                .map(|_| -> CallReply {
                    Box::pin(async {
                        Err(HostError::unsent(
                            "a durable client records each call before it dispatches it; the operation was not dispatched",
                        ))
                    })
                })
                .collect();
        }
        let (mut frames, mut waiters, mut replies) = (Vec::new(), Vec::new(), Vec::new());
        for (id, op) in calls {
            match prepare_call(&self.client, id, op, None) {
                Ok((frame, waiter, reply)) => {
                    frames.push(frame);
                    waiters.push(waiter);
                    replies.push(reply);
                }
                Err(e) => replies.push(Box::pin(async move { Err(e) })),
            }
        }
        if !frames.is_empty()
            && self
                .client
                .outgoing
                .send(Outgoing::Send {
                    frames,
                    delivery: Delivery::Immediate,
                    waiters,
                    idle: false,
                })
                .is_err()
        {
            return replies
                .into_iter()
                .map(|r| -> CallReply {
                    drop(r);
                    Box::pin(async {
                        Err(HostError::unsent(
                            "remote connection closed; the operation was not dispatched",
                        ))
                    })
                })
                .collect();
        }
        replies
    }
}

async fn recv_call_inbound(
    client: &Client,
    replies: &mut RepliesRx,
    requested: Duration,
) -> Result<(Inbound, bool), HostError> {
    let mut deadline = client
        .operation_timeout
        .and_then(|t| now().checked_add(t.saturating_add(requested)));
    loop {
        let Some((inbound, from_hand)) = recv_within(
            replies,
            deadline,
            "remote operation deadline elapsed; outcome unknown; no retry",
        )
        .await?
        else {
            return Err(error(
                "remote reply channel closed; operation outcome unknown",
            ));
        };
        if let Inbound::Frame(Frame::Update { update, .. }) = inbound {
            if let Some(ms) = update.get("await_ms").and_then(Value::as_u64) {
                extend_deadline(
                    &mut deadline,
                    client.operation_timeout,
                    Duration::from_millis(ms.min(MAX_AWAIT_EXTEND_MS)),
                );
            }
            continue;
        }
        return Ok((inbound, from_hand));
    }
}

fn prepare_call_frame(
    client: &Arc<Client>,
    id: u64,
    op: Op,
) -> Result<(Encoded, (u64, Waiter), RepliesRx, Pending, Duration), HostError> {
    client.not_dispatched()?;
    let requested = requested_yield(&op).0;
    let frame = client.request_frame(id, op);
    let text = fits(&frame, client.max_frame_bytes)
        .map_err(|e| HostError::unsent(format!("{e}; the operation was not dispatched")))?;
    let (reg, replies) = waiter(false);
    let guard = Pending {
        client: Arc::clone(client),
        id,
        session_id: None,
        origin: None,
        complete: false,
    };
    Ok(((frame, text), (id, reg), replies, guard, requested))
}

fn prepare_call(
    client: &Arc<Client>,
    id: u64,
    op: Op,
    barrier: Option<Arc<dyn RemoteBarrier>>,
) -> Result<(Encoded, (u64, Waiter), CallReply), HostError> {
    let (frame, reg, mut replies, guard, requested) = prepare_call_frame(client, id, op)?;
    let reply = Box::pin(async move {
        let (inbound, from_hand) =
            recv_call_inbound(&guard.client, &mut replies, requested).await?;
        let Some(result) = inbound.into_reply() else {
            return Err(error("unexpected operation reply"));
        };
        let result = result?;
        if from_hand {
            guard
                .client
                .settle_reply_behind(id, &result, barrier.as_deref());
        }
        result
            .map_err(replied)?
            .ok_or_else(|| error("hand omitted the tool result"))
    });
    Ok((frame, reg, reply))
}

fn recorded(op: &Op) -> Option<(String, String, Option<String>)> {
    match op {
        Op::Execute { context, .. } | Op::Wait { context, .. } | Op::Call { context, .. } => {
            Some((
                context.session_id.clone(),
                context.call_id.clone(),
                context.turn_id.clone(),
            ))
        }
        _ => None,
    }
}

impl Client {
    async fn record(
        &self,
        id: u64,
        recorded: Option<&(String, String, Option<String>)>,
        barrier: Option<&dyn RemoteBarrier>,
    ) -> Result<(), HostError> {
        let (Some(ledger), Some((sid, cid, tid))) = (&self.ledger, recorded) else {
            if let Some(b) = barrier {
                b.settle().await.map_err(|e| {
                    HostError::unsent(format!(
                        "the turn log was not saved: {e}; the operation was not dispatched"
                    ))
                })?;
            }
            return Ok(());
        };
        let req = RemoteRequest {
            id,
            session_id: sid.clone(),
            call_id: cid.clone(),
            turn_id: tid.clone(),
        };
        let sent = match barrier {
            Some(b) => ledger.sent_after(req, b).await,
            None => ledger.sent(req).await,
        };
        sent.map_err(|e| {
            HostError::unsent(format!(
                "the request was not recorded: {e}; the operation was not dispatched"
            ))
        })
    }

    fn settle_reply_behind(
        self: &Arc<Self>,
        id: u64,
        reply: &RemoteReply,
        barrier: Option<&dyn RemoteBarrier>,
    ) {
        let Some(ledger) = &self.ledger else {
            return;
        };
        let ride = barrier.and_then(|b| ledger.rider(id, reply).map(|c| b.ride(c)));
        let (client, reply) = (Arc::clone(self), reply.clone());
        nanocode_platform::spawn(async move { client.settle_reply(id, &reply, ride).await });
    }

    async fn settle_reply(
        &self,
        id: u64,
        reply: &RemoteReply,
        ride: Option<HostFuture<'static, bool>>,
    ) {
        let Some(ledger) = &self.ledger else {
            return;
        };
        let rode = match ride {
            Some(r) => r.await,
            None => false,
        };
        let rec = if rode {
            ledger.rode();
            Ok(())
        } else {
            ledger.replied(id, reply).await
        };
        match rec {
            Ok(()) if self.resumable => {
                self.unacked.update(|u| u.remove(&id));
                let _ = self.outgoing.send(Outgoing::frames(
                    vec![Frame::Ack { ids: vec![id] }],
                    Delivery::Immediate,
                ));
            }
            Ok(()) => {}
            Err(issue) => {
                nanocode_trace::error!(%issue, id, "remote reply not recorded; the hand keeps it");
            }
        }
    }

    fn orphan(self: &Arc<Self>, id: u64, w: &Waiter) -> Option<(Waiter, HostFuture<'static, ()>)> {
        if self.ledger.is_none() || !self.resumable {
            return None;
        }
        let (replies, rx) = mpsc::unbounded_channel();
        Some((
            Waiter {
                replies,
                written: Arc::clone(&w.written),
            },
            orphaned(Arc::downgrade(self), id, rx),
        ))
    }

    fn resumable_ids(&self, pending: &Waiters) -> Vec<u64> {
        let mut ids: Vec<u64> = pending
            .iter()
            .filter(|(_, w)| w.written.load(Ordering::SeqCst))
            .map(|(id, _)| *id)
            .collect();
        ids.extend(self.unacked.read(|u| u.keys().copied().collect::<Vec<_>>()));
        ids
    }

    fn probe(
        self: &Arc<Self>,
        id: u64,
        pending: &mut Waiters,
        callbacks: &mut FuturesUnordered<HostFuture<'static, ()>>,
    ) -> Option<Frame> {
        if self.ledger.is_none()
            || !self.resumable
            || pending.contains_key(&id)
            || self.unacked.read(|u| u.contains_key(&id))
        {
            return None;
        }
        let mut ids = self.resumable_ids(pending);
        ids.push(id);
        ids.sort_unstable();
        ids.dedup();
        let (w, rx) = waiter(true);
        pending.insert(id, w);
        callbacks.push(orphaned(Arc::downgrade(self), id, rx));
        Some(Frame::Resume { pending: ids })
    }

    fn adoption(&self, session_id: &str) -> Adoption {
        self.adoptions.update(|a| {
            a.entry(session_id.to_owned())
                .or_insert_with(|| Adoption::Awaited(Arc::default()))
                .clone()
        })
    }

    fn clear_session(&self, session_id: &str) {
        self.callbacks
            .update(|cb| cb.retain(|(s, _), _| s != session_id));
        self.adoptions.update(|a| a.remove(session_id));
        self.receipts
            .update(|r| r.retain(|(s, _), _| s != session_id));
        self.served
            .update(|sv| sv.retain(|_, a| a.session_id != session_id));
        self.answers.forget(&answer_key(session_id, ""));
        self.turns.update(|t| t.remove(session_id));
        let cancelled = self.running.update(|r| {
            let list: Vec<_> = r
                .iter()
                .filter(|(_, (s, _))| s == session_id)
                .map(|(id, (_, a))| (*id, a.clone()))
                .collect();
            for (id, _) in &list {
                r.remove(id);
            }
            list
        });
        for (_, abort) in cancelled {
            abort.abort();
        }
    }

    fn dispatch(
        &self,
        frame: Encoded,
        delivery: Delivery,
        waiter: Option<(u64, Waiter)>,
    ) -> Result<(), HostError> {
        let idle = match &frame.0 {
            Frame::Request { operation, .. } => stops(operation).is_some_and(|sid| {
                self.callbacks.read(|cb| !cb.keys().any(|(s, _)| s == sid))
                    && self.running.read(|r| !r.values().any(|(s, _)| s == sid))
            }),
            _ => false,
        };
        if let Frame::Request {
            operation: Op::Cancel { session_id },
            ..
        } = &frame.0
        {
            self.clear_session(session_id);
        }
        self.outgoing
            .send(Outgoing::Send {
                frames: vec![frame],
                delivery,
                waiters: waiter.into_iter().collect(),
                idle,
            })
            .map_err(error)
    }

    fn receive_inbound(
        self: &Arc<Self>,
        inbound: Inbound,
        pending: &mut Waiters,
    ) -> Result<Option<HostFuture<'static, ()>>, HostError> {
        match inbound {
            reply @ (Inbound::RawReply(id, _) | Inbound::Frame(Frame::Reply { id, .. })) => {
                self.receive_reply(id, reply, pending);
                Ok(None)
            }
            Inbound::Frame(frame) => self.receive(frame, pending),
        }
    }

    fn receive_reply(self: &Arc<Self>, id: u64, reply: Inbound, pending: &mut Waiters) {
        let reply = if let Some(w) = pending.remove(&id) {
            if self.ledger.is_some() && self.resumable {
                self.unacked.update(|u| u.insert(id, ()));
            }
            match w.replies.send((reply, true)) {
                Ok(()) => return,
                Err(u) => u.0.0,
            }
        } else {
            reply
        };
        if self.unacked.read(|u| u.contains_key(&id))
            && let Some(Ok(res)) = reply.into_reply()
            && let Ok(res) = executed(res)
        {
            self.settle_reply_behind(id, &res, None);
        }
    }

    fn receive(
        self: &Arc<Self>,
        frame: Frame,
        pending: &mut Waiters,
    ) -> Result<Option<HostFuture<'static, ()>>, HostError> {
        match frame {
            Frame::Update { id, .. } => {
                if let Some(w) = pending.get(&id) {
                    let _ = w.replies.send((Inbound::Frame(frame), true));
                }
            }
            Frame::CallbackCancel { id } => {
                if let Some((_, abort)) = self.running.update(|r| r.remove(&id)) {
                    abort.abort();
                }
            }
            Frame::DetachedUpdate {
                session_id,
                origin_call_id,
                update,
            } => {
                let key = (session_id, origin_call_id);
                if let Some(obs) = self
                    .callbacks
                    .read(|cb| cb.get(&key).map(|s| Arc::clone(&s.observer)))
                {
                    obs.deliver(update, &self.answers, &key.0)?;
                }
            }
            Frame::DetachedComplete {
                session_id,
                origin_call_id,
            } => self.settle(session_id, origin_call_id, None, None),
            Frame::Callback {
                id,
                name,
                input,
                freeform,
                context,
                hand,
            } => {
                if self.served_again(id) {
                    return Ok(None);
                }
                let mut kept = input.clone();
                if let (Some(h), Value::Object(fields)) = (&hand, &mut kept) {
                    fields.insert("hand".into(), Value::String(h.clone()));
                }
                self.answers.keep(
                    answer_key(&context.session_id, &asked_key(&context.call_id)),
                    kept,
                );
                return Ok(Some(
                    self.callback(id, name, input, freeform, context, hand),
                ));
            }
            _ => return Err(error("unexpected runner frame")),
        }
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    fn callback(
        self: &Arc<Self>,
        id: u64,
        name: String,
        input: Value,
        freeform: bool,
        context: RemoteContext,
        hand: Option<String>,
    ) -> HostFuture<'static, ()> {
        let recorded = answer_key(&context.session_id, &context.call_id);
        let answers = Arc::clone(&self.answers);
        let key = (
            context.session_id.clone(),
            origin(&context.call_id).to_owned(),
        );
        let local = self.callbacks.read(|cb| {
            cb.get(&key).map(|s| {
                (
                    s.tools
                        .iter()
                        .find(|t| t.definition().name() == name)
                        .cloned(),
                    s.context.clone(),
                )
            })
        });
        let (adopter, client) = (Arc::downgrade(self), Arc::downgrade(self));
        let hands = Option::clone(&self.hands.get());
        let durable = self.ledger.is_some();
        let session_id = context.session_id.clone();
        let delivery = if hand.is_some() {
            Delivery::Immediate
        } else {
            Delivery::Durable
        };
        let (abort, reg) = AbortHandle::new_pair();
        self.running.update(|r| {
            r.insert(id, (context.session_id.clone(), abort.clone()));
        });
        let outgoing = self.outgoing.clone();
        let held = self
            .receipts
            .update(|r| Arc::downgrade(r.entry(key.clone()).or_default()));
        let max_frame_bytes = self.max_frame_bytes;
        let nested_call_id = context.call_id.clone();
        Box::pin(async move {
            let execution = Abortable::new(
                async move {
                    let local = match local {
                        Some(l) => Some(l),
                        None => adopted(&adopter, &context.session_id, &name).await,
                    };
                    let get_hands = |msg: &str| {
                        hands
                            .or_else(|| {
                                adopter
                                    .upgrade()
                                    .and_then(|c| Option::clone(&c.hands.get()))
                            })
                            .ok_or_else(|| error(msg))
                    };
                    let (tool, mut auth) = local.ok_or_else(|| {
                        if hand.is_none() && name == crate::embedded::COPY_HOST_TOOL {
                            error("brain callback origin for cross-hand copy unavailable")
                        } else if let Some(h) = &hand {
                            error(format!(
                                "brain callback origin for `{name}` on hand `{h}` unavailable"
                            ))
                        } else {
                            error(format!("brain callback tool `{name}` unavailable"))
                        }
                    })?;
                    auth.call_id = context.call_id;
                    let owned = auth.owned();
                    let ctx = owned.as_context().with_deferred_output();
                    let mut output = if hand.is_none() && name == crate::embedded::COPY_HOST_TOOL {
                        let hands = get_hands("this brain does not route cross-hand copy")?;
                        let req = super::parse_copy_request(input)?;
                        hands
                            .copy(
                                req.from_hand.as_deref(),
                                &req.from_path,
                                req.to_hand.as_deref(),
                                &req.to_path,
                                ctx,
                            )
                            .await
                    } else if let Some(hand) = hand {
                        let hands = get_hands("this brain does not route calls between hands")?;
                        if durable {
                            hands.call_once(&hand, &name, input, ctx).await
                        } else {
                            hands.call(&hand, &name, input, ctx).await
                        }
                    } else {
                        let Some(tool) = tool else {
                            return Err(error(format!("brain callback tool `{name}` unavailable")));
                        };
                        let input = if freeform {
                            Ok(ToolInput::Freeform(
                                input
                                    .as_str()
                                    .ok_or_else(|| error("freeform callback must be a string"))?
                                    .into(),
                            ))
                        } else {
                            nested_tool_input(&tool.definition(), &name, input)
                        };
                        match input {
                            Ok(i) => tool.execute(i, ctx).await.map_err(error)?,
                            Err(refused) => refused,
                        }
                    };
                    let receipts = output.take_receipts();
                    if !receipts.is_empty()
                        && let Some(held) = held.upgrade()
                    {
                        for r in &receipts {
                            r.carried_by(None);
                        }
                        held.update(|h| {
                            h.receipts.extend(
                                receipts
                                    .iter()
                                    .cloned()
                                    .map(|r| (nested_call_id.clone(), r)),
                            );
                        });
                    }
                    answers.record(recorded, &output);
                    encode_output(output)
                },
                reg,
            );
            if let Ok(result) = execution.await {
                let mut frame = Frame::CallbackResult {
                    id,
                    result: result.map_err(|e: HostError| e.to_string()),
                };
                let text = match fits(&frame, max_frame_bytes) {
                    Ok(t) => t,
                    Err(e) => match max_frame_bytes.and_then(|l| fit_images(&frame, l)) {
                        Some((fitted, t)) => {
                            frame = fitted;
                            Some(t)
                        }
                        None => {
                            frame = Frame::CallbackResult {
                                id,
                                result: Err(format!(
                                    "{e}; the brain callback's result was not sent"
                                )),
                            };
                            None
                        }
                    },
                };
                if let (Some(c), Frame::CallbackResult { result, .. }) = (client.upgrade(), &frame)
                {
                    let ans = Arc::new(Answered {
                        session_id,
                        result: result.clone(),
                        text: text.clone(),
                        delivery,
                    });
                    c.served.update(|sv| sv.insert(id, Arc::clone(&ans)));
                }
                let _ = outgoing.send(Outgoing::Send {
                    frames: vec![(frame, text)],
                    delivery,
                    waiters: Vec::new(),
                    idle: false,
                });
            }
            if let Some(c) = client.upgrade() {
                c.running.update(|r| r.remove(&id));
            }
        })
    }

    fn served_again(&self, id: u64) -> bool {
        if self.running.read(|r| r.contains_key(&id)) {
            return true;
        }
        let Some(ans) = self.served.read(|sv| sv.get(&id).cloned()) else {
            return false;
        };
        let _ = self.outgoing.send(Outgoing::Send {
            frames: vec![(
                Frame::CallbackResult {
                    id,
                    result: ans.result.clone(),
                },
                ans.text.clone(),
            )],
            delivery: ans.delivery,
            waiters: Vec::new(),
            idle: false,
        });
        true
    }

    fn resume_pending(&self, pending: &Waiters) -> Result<(), HostError> {
        let mut ids = self.resumable_ids(pending);
        ids.sort_unstable();
        self.outgoing
            .send(Outgoing::frames(
                vec![Frame::Resume { pending: ids }],
                Delivery::Immediate,
            ))
            .map_err(error)
    }

    fn clear_callbacks(&self) {
        for (_, (_, abort)) in self.running.update(std::mem::take) {
            abort.abort();
        }
        self.callbacks.set(Map::new());
        self.receipts.set(Map::new());
        self.served.set(Map::new());
        self.answers.forget("");
    }

    fn terminate(&self, msg: &str, pending: &mut Waiters) {
        self.failure.set(Some(msg.to_owned()));
        self.clear_callbacks();
        self.adoptions.set(Map::new());
        fail_pending(
            pending,
            &format!("{msg}; the dispatched operation has an unknown outcome and was not retried"),
            &format!("{msg}; the operation was not dispatched"),
        );
    }

    fn mark_truncated(&self, session_id: &str, origin: &str) {
        let key = (session_id.to_owned(), origin.to_owned());
        let held = self
            .receipts
            .update(|r| Arc::clone(r.entry(key.clone()).or_default()));
        held.update(|h| h.truncated = true);
    }

    fn settle(
        &self,
        session_id: String,
        origin: String,
        carrier: Option<(&str, Option<&str>)>,
        execution: Option<&CodeModeExecution>,
    ) {
        self.answers
            .forget(&answer_key(&session_id, &format!("{origin}/")));
        let key = (session_id, origin);
        self.callbacks.update(|cb| cb.remove(&key));
        let held = self.receipts.update(|r| r.remove(&key));
        if let (Some(held), Some((call_id, turn_id)), Some(exec)) = (held, carrier, execution) {
            let state = held.update(std::mem::take);
            if exec.success && !exec.truncated && !state.truncated {
                let binds_post = mutated(Mutation::BindsPostCell);
                for (nested_id, receipt) in state.receipts {
                    let post_cell = exec
                        .nested_calls
                        .iter()
                        .any(|c| c.call_id == nested_id && c.settled_after_script);
                    if !post_cell || binds_post {
                        receipt.carried_by_in_turn(call_id, turn_id);
                    }
                }
            }
        }
    }

    fn local_tools_key(&self, definitions: &[ToolDefinition]) -> Option<String> {
        if let Some(key) = self.local_tools_keyed.read(|k| {
            k.as_ref()
                .filter(|(known, _)| known.as_slice() == definitions)
                .map(|(_, key)| key.clone())
        }) {
            return Some(key);
        }
        let key = local_tools_key(definitions)?;
        self.local_tools_keyed
            .set(Some((definitions.to_vec(), key.clone())));
        Some(key)
    }

    fn elide_local_tools(&self, mut op: Op) -> (Op, Option<Op>) {
        if let Op::Execute {
            source,
            context,
            local_tools,
            local_tools_key: slot @ None,
            hand,
            selected_tools,
        } = &mut op
            && self.caches_local_tools
            && !local_tools.is_empty()
            && let Some(key) = self.local_tools_key(local_tools)
        {
            let full = Op::Execute {
                source: source.clone(),
                context: context.clone(),
                local_tools: std::mem::take(local_tools),
                local_tools_key: Some(key.clone()),
                hand: hand.clone(),
                selected_tools: selected_tools.clone(),
            };
            *slot = Some(key);
            return (op, Some(full));
        }
        (op, None)
    }

    const fn request_frame(&self, id: u64, operation: Op) -> Frame {
        Frame::Request {
            id,
            operation,
            max_frame_bytes: self.max_frame_bytes,
            resumable: self.resumable,
            extend_yield: self.operation_timeout.is_some(),
        }
    }

    fn not_dispatched(&self) -> Result<(), HostError> {
        match Option::clone(&self.failure.get()) {
            Some(f) => Err(error(format!("{f}; the operation was not dispatched"))),
            None => Ok(()),
        }
    }
}

fn fail_pending(pending: &mut Waiters, uncertain: &str, unsent: &str) {
    let mut ended: Vec<_> = pending.drain().collect();
    ended.sort_unstable_by_key(|(id, _)| *id);
    for (id, w) in ended {
        let msg = if w.written.load(Ordering::SeqCst) {
            uncertain
        } else {
            unsent
        };
        let _ = w
            .replies
            .send((Inbound::RawReply(id, Err(msg.to_owned())), false));
    }
}

fn drain_outgoing(frames: &mut mpsc::UnboundedReceiver<Outgoing>, pending: &mut Waiters) {
    while let Ok(next) = frames.try_recv() {
        match next {
            Outgoing::Send { waiters, .. } => pending.extend(waiters),
            Outgoing::Forget(id) => {
                pending.remove(&id);
            }
            Outgoing::Probe(_) | Outgoing::Boundary(_) => {}
        }
    }
}

enum Receiving<'a> {
    Raw(HostFuture<'a, Result<Vec<String>, HostError>>),
    Frames(HostFuture<'a, Result<Vec<Frame>, HostError>>),
}

impl<'a> Receiving<'a> {
    fn next(link: &'a impl RemoteLink) -> Self {
        match link.receive_raw() {
            Some(fut) => Self::Raw(fut),
            None => Self::Frames(link.receive()),
        }
    }

    fn poll(
        &mut self,
        cx: &mut std::task::Context<'_>,
        limit: usize,
    ) -> Poll<Result<Vec<Inbound>, HostError>> {
        match self {
            Self::Raw(fut) => fut.as_mut().poll(cx).map(|res| {
                res.and_then(|texts| texts.iter().map(|t| decode_inbound(t, limit)).collect())
            }),
            Self::Frames(fut) => fut
                .as_mut()
                .poll(cx)
                .map(|res| res.map(|fs| fs.into_iter().map(Inbound::Frame).collect())),
        }
    }
}

#[derive(Default)]
struct DriverState {
    acks: Vec<u64>,
    ack_due: Option<HostFuture<'static, ()>>,
    dispatched: HashMap<u64, String>,
    controls: HashSet<u64>,
    boundaries: HashMap<String, Vec<Frame>>,
    quieted: HashSet<String>,
    cancelling: HashMap<u64, String>,
}

impl DriverState {
    fn clear(&mut self) {
        self.acks.clear();
        self.ack_due = None;
        self.dispatched.clear();
        self.controls.clear();
        self.boundaries.clear();
        self.quieted.clear();
        self.cancelling.clear();
    }
}

#[allow(clippy::too_many_lines)]
async fn drive(
    client: Weak<Client>,
    link: impl RemoteLink,
    mut runtime: Option<String>,
    mut frames: mpsc::UnboundedReceiver<Outgoing>,
    mut stopped: oneshot::Receiver<()>,
    mut pending: Waiters,
) -> String {
    let mut callbacks = FuturesUnordered::new();
    let mut ds = DriverState::default();
    let result = {
        let limit = link.max_frame_bytes().unwrap_or(usize::MAX);
        let mut receiving = Receiving::next(&link);
        let mut sending: Option<Sending<'_>> = None;
        let result = poll_fn(|cx| {
            loop {
                if stopped.poll_unpin(cx).is_ready() {
                    return Poll::Ready(Ok(()));
                }
                let mut progressed = false;
                if let Some((send, ids, settled)) = sending.as_mut() {
                    match send.as_mut().poll(cx) {
                        Poll::Ready(Ok(())) => {
                            mark_written(&pending, ids);
                            send_raw_replies(settled, &mut pending, None);
                            sending = None;
                            progressed = true;
                        }
                        Poll::Ready(Err(issue))
                            if !issue.refused_requests().is_empty()
                                && issue.refused_requests().iter().all(|id| ids.contains(id)) =>
                        {
                            let refused = issue.refused_requests();
                            let sent: Vec<u64> = ids
                                .iter()
                                .copied()
                                .filter(|id| !refused.contains(id))
                                .collect();
                            mark_written(&pending, &sent);
                            let msg =
                                format!("{}; the operation was not dispatched", issue.message());
                            send_raw_replies(refused, &mut pending, Some(&msg));
                            for id in refused {
                                ds.dispatched.remove(id);
                            }
                            settled.retain(|id| !refused.contains(id));
                            send_raw_replies(settled, &mut pending, None);
                            sending = None;
                            progressed = true;
                        }
                        Poll::Ready(Err(issue)) => {
                            if !issue.is_unsent() {
                                mark_written(&pending, ids);
                            }
                            sending = None;
                            return Poll::Ready(Err(issue));
                        }
                        Poll::Pending => {}
                    }
                }
                match receiving.poll(cx, limit) {
                    Poll::Ready(Ok(received)) => {
                        let Some(c) = client.upgrade() else {
                            return Poll::Ready(Ok(()));
                        };
                        for inbound in received {
                            if let Inbound::Frame(Frame::Catalog {
                                runtime_id,
                                resumable,
                                ..
                            }) = inbound
                            {
                                let Some(rid) = runtime_id.filter(|_| resumable && c.resumable)
                                else {
                                    return Poll::Ready(Err(error(HAND_RESTARTED)));
                                };
                                if runtime.as_ref() != Some(&rid) {
                                    if let Some((_, ids, _)) = sending.take() {
                                        mark_written(&pending, &ids);
                                    }
                                    callbacks = FuturesUnordered::new();
                                    ds.clear();
                                    c.clear_callbacks();
                                    c.unacked.set(Map::new());
                                    drain_outgoing(&mut frames, &mut pending);
                                    fail_pending(&mut pending, HAND_RESTARTED, RESTART_UNSENT);
                                    runtime = Some(rid);
                                }
                                if let Err(e) = c.resume_pending(&pending) {
                                    return Poll::Ready(Err(e));
                                }
                                continue;
                            }
                            let meta = match &inbound {
                                Inbound::Frame(Frame::Reply { id, result }) => {
                                    Some((*id, result.is_ok()))
                                }
                                Inbound::RawReply(id, result) => Some((*id, result.is_ok())),
                                _ => None,
                            };
                            if let Some((id, ok)) = meta {
                                if let Some(s) = ds.cancelling.remove(&id)
                                    && ok
                                {
                                    ds.quieted.insert(s);
                                }
                                ds.dispatched.remove(&id);
                                let ctrl = ds.controls.remove(&id);
                                let unawaited = ctrl || !pending.contains_key(&id);
                                let rec = c.ledger.is_some() && !ctrl;
                                if c.resumable && !rec && (!c.settles || unawaited) {
                                    ds.acks.push(id);
                                }
                            }
                            match c.receive_inbound(inbound, &mut pending) {
                                Ok(Some(cb)) => callbacks.push(cb),
                                Ok(None) => {}
                                Err(e) => return Poll::Ready(Err(e)),
                            }
                        }
                        link.changed();
                        receiving = Receiving::next(&link);
                        progressed = true;
                    }
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Pending => {}
                }
                if sending.is_none() {
                    let (mut batch, mut settled) = (Vec::new(), Vec::new());
                    let mut delivery = Delivery::Immediate;
                    while let Poll::Ready(next) = frames.poll_recv(cx) {
                        match next {
                            None => return Poll::Ready(Ok(())),
                            Some(Outgoing::Send {
                                frames,
                                delivery: mut needs,
                                waiters,
                                idle,
                            }) => {
                                let mut skipped = Vec::new();
                                let frames = quiet(
                                    &mut ds.quieted,
                                    &mut ds.cancelling,
                                    frames,
                                    &mut skipped,
                                );
                                let frames = release(&mut ds.boundaries, frames);
                                for (frame, _) in &frames {
                                    let Frame::Request { id, operation, .. } = frame else {
                                        continue;
                                    };
                                    if let Some(s) = works(operation) {
                                        ds.dispatched.insert(*id, s.to_owned());
                                    } else {
                                        ds.controls.insert(*id);
                                        if let Some(s) = stops(operation)
                                            && idle
                                            && waiters.iter().any(|(w, _)| w == id)
                                            && !ds.dispatched.values().any(|w| w == s)
                                        {
                                            needs = Delivery::Immediate;
                                            settled.push(*id);
                                        }
                                    }
                                }
                                pending.extend(waiters);
                                send_raw_replies(&skipped, &mut pending, None);
                                if needs == Delivery::Durable {
                                    delivery = needs;
                                }
                                batch.extend(frames);
                            }
                            Some(Outgoing::Forget(id)) => {
                                if let Some(w) = pending.remove(&id)
                                    && let Some(c) = client.upgrade()
                                    && let Some((kept, rec)) = c.orphan(id, &w)
                                {
                                    pending.insert(id, kept);
                                    callbacks.push(rec);
                                }
                            }
                            Some(Outgoing::Probe(id)) => {
                                if let Some(c) = client.upgrade()
                                    && let Some(r) = c.probe(id, &mut pending, &mut callbacks)
                                {
                                    batch.push((r, None));
                                }
                            }
                            Some(Outgoing::Boundary(frame)) => hold(&mut ds.boundaries, frame),
                        }
                    }
                    if !ds.acks.is_empty() {
                        let due = ds.ack_due.get_or_insert_with(|| Box::pin(sleep(ACK_DELAY)));
                        if !batch.is_empty() || due.as_mut().poll(cx).is_ready() {
                            ds.ack_due = None;
                            batch.insert(
                                0,
                                (
                                    Frame::Ack {
                                        ids: std::mem::take(&mut ds.acks),
                                    },
                                    None,
                                ),
                            );
                        }
                    }
                    if !batch.is_empty() {
                        let ids = batch
                            .iter()
                            .filter_map(|(f, _)| match f {
                                Frame::Request { id, .. } => Some(*id),
                                _ => None,
                            })
                            .collect();
                        sending = Some((link.send_encoded(batch, delivery), ids, settled));
                        continue;
                    }
                }
                while let Poll::Ready(Some(())) = callbacks.poll_next_unpin(cx) {
                    link.changed();
                    progressed = true;
                }
                if !progressed {
                    return Poll::Pending;
                }
            }
        })
        .await;
        if let Some((_, ids, _)) = sending.take() {
            mark_written(&pending, &ids);
        }
        result
    };
    drop(callbacks);
    frames.close();
    drain_outgoing(&mut frames, &mut pending);
    let message = result.map_or_else(|e| e.to_string(), |()| LOCAL_CLOSED.to_owned());
    if let Some(c) = client.upgrade() {
        c.terminate(&message, &mut pending);
    }
    link.close(&message).await;
    message
}

struct Pending {
    client: Arc<Client>,
    id: u64,
    session_id: Option<String>,
    origin: Option<(String, String)>,
    complete: bool,
}

impl Drop for Pending {
    fn drop(&mut self) {
        let _ = self.client.outgoing.send(Outgoing::Forget(self.id));
        if !self.complete {
            if let Some((sid, origin)) = self.origin.take() {
                self.client.settle(sid, origin, None, None);
            }
            if let Some(session_id) = self.session_id.take() {
                let id = self.client.next.fetch_add(1, Ordering::Relaxed);
                let _ = self.client.outgoing.send(Outgoing::frames(
                    vec![self.client.request_frame(
                        id,
                        Op::CancelTurn {
                            session_id,
                            turn_id: None,
                        },
                    )],
                    Delivery::Immediate,
                ));
            }
        }
    }
}

impl RemoteClient {
    async fn requested(
        &self,
        mut op: Op,
        tools: Vec<Arc<dyn Tool>>,
        mut observer: Option<&mut dyn CodeModeObserver>,
        barrier: Option<&dyn RemoteBarrier>,
    ) -> Result<Option<CodeModeExecution>, HostError> {
        let client = &self.client;
        client.not_dispatched()?;
        if client.operation_timeout.is_some() && mutated(Mutation::ForceRemote10sYield) {
            match &mut op {
                Op::Execute { source, .. } => {
                    if let Cow::Owned(named) = source_yielding(source, DEFAULT_YIELD) {
                        *source = named;
                    }
                }
                Op::Wait { input, .. } => {
                    if let Cow::Owned(named) = wait_yielding(input, DEFAULT_YIELD) {
                        *input = named;
                    }
                }
                _ => {}
            }
        }
        let executed = match &op {
            Op::Execute { context, .. } => Some(context.clone()),
            _ => None,
        };
        let origin_call_id = executed.as_ref().map(|c| c.call_id.clone());
        let (carrier, session_id) = match &op {
            Op::Execute { context, .. } | Op::Wait { context, .. } => (
                Some((context.call_id.clone(), context.turn_id.clone())),
                Some(context.session_id.clone()),
            ),
            _ => (None, None),
        };
        let (requested, default_yield) = requested_yield(&op);
        let delivery = delivery(&op);
        let recorded = recorded(&op);
        let (op, mut full) = client.elide_local_tools(op);
        let id = client.next.fetch_add(1, Ordering::Relaxed);
        let frame = client.request_frame(id, op);
        let text = fits(&frame, client.max_frame_bytes)
            .map_err(|e| error(format!("{e}; the operation was not dispatched")))?;
        client.record(id, recorded.as_ref(), barrier).await?;
        if let Some(context) = executed {
            let generation = client
                .turns
                .read(|t| t.get(&context.session_id).copied())
                .unwrap_or(0);
            let key = (context.session_id.clone(), context.call_id.clone());
            let state = CallbackState {
                tools,
                context,
                generation,
                observer: Arc::default(),
            };
            client.callbacks.modify(|cb| {
                if cb.contains_key(&key) {
                    return Err(error("callback origin is already active"));
                }
                cb.insert(key.clone(), state.clone());
                Ok(())
            })?;
        }
        let (reg, mut replies) = waiter(false);
        let mut guard = Pending {
            client: Arc::clone(client),
            id,
            session_id: session_id.clone(),
            origin: session_id.clone().zip(origin_call_id.clone()),
            complete: false,
        };
        client
            .dispatch((frame, text), delivery, Some((id, reg)))
            .map_err(|_| error("remote connection closed; the operation was not dispatched"))?;
        let elapsed =
            "remote operation deadline elapsed; outcome unknown; cancellation requested; no retry";
        let mut deadline = client
            .operation_timeout
            .and_then(|t| now().checked_add(t.saturating_add(requested)));
        let result: Result<Option<CodeModeExecution>, HostError> = async {
            let mut received = match &session_id {
                Some(sid) => ReceivedCalls::default().answered(Arc::clone(&client.answers), sid),
                None => ReceivedCalls::default(),
            };
            let mut undelivered = None;
            while let Some((inbound, from_hand)) =
                recv_within(&mut replies, deadline, elapsed).await?
            {
                let frame = match inbound {
                    Inbound::Frame(f) => f,
                    Inbound::RawReply(id, res) => Frame::Reply {
                        id,
                        result: raw_to_remote_reply(res)?,
                    },
                };
                match frame {
                    Frame::Reply {
                        result: Err(msg), ..
                    } if msg == LOCAL_TOOLS_UNKNOWN && full.is_some() => {
                        let Some(op) = full.take() else {
                            continue;
                        };
                        if from_hand && client.ledger.is_some() {
                            let _ = client.outgoing.send(Outgoing::frames(
                                vec![Frame::Ack {
                                    ids: vec![guard.id],
                                }],
                                Delivery::Immediate,
                            ));
                        }
                        let id = client.next.fetch_add(1, Ordering::Relaxed);
                        let frame = client.request_frame(id, op);
                        let text = fits(&frame, client.max_frame_bytes)
                            .map_err(|e| error(format!("{e}; the operation was not dispatched")))?;
                        client.record(id, recorded.as_ref(), barrier).await?;
                        let reg;
                        (reg, replies) = waiter(false);
                        guard.id = id;
                        client
                            .dispatch((frame, text), delivery, Some((id, reg)))
                            .map_err(|_| {
                                error("remote connection closed; the operation was not dispatched")
                            })?;
                    }
                    Frame::Reply { result, .. } => {
                        let result = match result {
                            Ok(Some(mut v)) => {
                                received.execution(&mut v)?;
                                Ok(Some(v))
                            }
                            other => other,
                        };
                        if from_hand {
                            client.settle_reply_behind(guard.id, &result, barrier);
                        }
                        let result = result.map_err(replied)?;
                        if let Some(issue) = undelivered {
                            return Err(issue);
                        }
                        return result
                            .map(|v| serde_json::from_value(v).map_err(error))
                            .transpose();
                    }
                    Frame::Update { update, .. } => {
                        if let Some(ms) = update.get("await_ms").and_then(Value::as_u64) {
                            extend_deadline(
                                &mut deadline,
                                client.operation_timeout,
                                Duration::from_millis(ms.min(MAX_AWAIT_EXTEND_MS)),
                            );
                            continue;
                        }
                        if default_yield && let Some(ms) = fallback_bash_extend_ms(&update) {
                            extend_deadline(
                                &mut deadline,
                                client.operation_timeout,
                                Duration::from_millis(ms),
                            );
                        }
                        if undelivered.is_none()
                            && let Err(issue) = received.deliver(observer.as_deref_mut(), update)
                        {
                            undelivered = Some(issue);
                        }
                    }
                    _ => return Err(error("unexpected operation reply")),
                }
            }
            Err(error(
                "remote reply channel closed; operation outcome unknown",
            ))
        }
        .await;
        if let Some(session_id) = session_id {
            if let Ok(Some(exec)) = &result
                && let Some(cell) = exec.cell.as_ref().filter(|c| c.running)
            {
                let generation = client
                    .turns
                    .read(|t| t.get(&session_id).copied())
                    .unwrap_or(0);
                let key = (session_id.clone(), cell.origin_call_id.clone());
                client.callbacks.update(|cb| {
                    if let Some(s) = cb.get_mut(&key) {
                        s.generation = generation;
                    }
                });
                if exec.truncated {
                    client.mark_truncated(&session_id, &cell.origin_call_id);
                }
            }
            let completed = match &result {
                Ok(Some(exec)) => match &exec.cell {
                    Some(c) if c.running => None,
                    Some(c) => Some(c.origin_call_id.clone()),
                    None => origin_call_id,
                },
                Err(_) => origin_call_id,
                Ok(None) => None,
            };
            if let Some(origin) = completed {
                let (carrier, exec) = match (&result, &carrier) {
                    (Ok(Some(e)), Some((call, turn))) => {
                        (Some((call.as_str(), turn.as_deref())), Some(e))
                    }
                    _ => (None, None),
                };
                client.settle(session_id, origin, carrier, exec);
            }
        }
        guard.complete = true;
        result
    }

    async fn called(
        &self,
        op: Op,
        barrier: Option<Arc<dyn RemoteBarrier>>,
    ) -> Result<Value, HostError> {
        let client = &self.client;
        let id = client.next.fetch_add(1, Ordering::Relaxed);
        let rec = recorded(&op);
        let (frame, reg, reply) = prepare_call(client, id, op, barrier.clone())?;
        client.record(id, rec.as_ref(), barrier.as_deref()).await?;
        client
            .dispatch(frame, Delivery::Immediate, Some(reg))
            .map_err(|_| error("remote connection closed; the operation was not dispatched"))?;
        reply.await
    }
}

impl RemoteTransport for RemoteClient {
    fn supports_tool_selection(&self) -> bool {
        self.client.tool_selection
    }
    fn adopt(&self, context: &RemoteContext, tools: Vec<Arc<dyn Tool>>) {
        let held = Adoption::Held {
            tools,
            context: RemoteContext {
                history: Arc::default(),
                ..context.clone()
            },
        };
        if let Some(Adoption::Awaited(sig)) = self
            .client
            .adoptions
            .update(|a| a.insert(context.session_id.clone(), held.clone()))
        {
            sig.fire();
        }
    }
    fn delivered(&self, context: &RemoteContext, execution: &CodeModeExecution) {
        let origin = match &execution.cell {
            Some(c) if c.running => return,
            Some(c) => c.origin_call_id.clone(),
            None => context.call_id.clone(),
        };
        self.client.settle(
            context.session_id.clone(),
            origin,
            Some((&context.call_id, context.turn_id.as_deref())),
            Some(execution),
        );
    }
    fn request<'a>(
        &'a self,
        op: Op,
        tools: Vec<Arc<dyn Tool>>,
        observer: Option<&'a mut dyn CodeModeObserver>,
    ) -> HostFuture<'a, Result<Option<CodeModeExecution>, HostError>> {
        Box::pin(self.requested(op, tools, observer, None))
    }
    fn request_after<'a>(
        &'a self,
        op: Op,
        tools: Vec<Arc<dyn Tool>>,
        observer: Option<&'a mut dyn CodeModeObserver>,
        barrier: Arc<dyn RemoteBarrier>,
    ) -> HostFuture<'a, Result<Option<CodeModeExecution>, HostError>> {
        Box::pin(async move { self.requested(op, tools, observer, Some(&*barrier)).await })
    }
    fn call(&self, op: Op) -> HostFuture<'_, Result<Value, HostError>> {
        Box::pin(self.called(op, None))
    }
    fn call_after(
        &self,
        op: Op,
        barrier: Arc<dyn RemoteBarrier>,
    ) -> HostFuture<'_, Result<Value, HostError>> {
        Box::pin(async move { self.called(op, Some(barrier)).await })
    }
    fn call_output(
        &self,
        op: Op,
        barrier: Option<Arc<dyn RemoteBarrier>>,
    ) -> HostFuture<'_, Result<ToolOutput, HostError>> {
        Box::pin(async move {
            let client = &self.client;
            let id = client.next.fetch_add(1, Ordering::Relaxed);
            let rec = recorded(&op);
            let (frame, reg, mut replies, guard, requested) = prepare_call_frame(client, id, op)?;
            client.record(id, rec.as_ref(), barrier.as_deref()).await?;
            client
                .dispatch(frame, Delivery::Immediate, Some(reg))
                .map_err(|_| error("remote connection closed; the operation was not dispatched"))?;
            let (inbound, from_hand) =
                recv_call_inbound(&guard.client, &mut replies, requested).await?;
            match inbound {
                Inbound::RawReply(_, result) if !(from_hand && guard.client.ledger.is_some()) => {
                    if from_hand {
                        guard
                            .client
                            .settle_reply_behind(id, &Ok(None), barrier.as_deref());
                    }
                    let raw = result
                        .map_err(replied)?
                        .ok_or_else(|| error("hand omitted the tool result"))?;
                    output_from_raw(raw.get())
                }
                other => {
                    let Some(result) = other.into_reply() else {
                        return Err(error("unexpected operation reply"));
                    };
                    let result = result?;
                    if from_hand {
                        guard
                            .client
                            .settle_reply_behind(id, &result, barrier.as_deref());
                    }
                    output_from_wire(
                        result
                            .map_err(replied)?
                            .ok_or_else(|| error("hand omitted the tool result"))?,
                    )
                }
            }
        })
    }
    fn route_hands(&self, hands: Arc<dyn HandCalls>) {
        self.client.hands.set(Some(hands));
    }
    fn notify(&self, op: Op) -> Result<(), HostError> {
        if let Op::BeginTurn { session_id } = &op {
            self.client.turns.update(|t| {
                *t.entry(session_id.clone()).or_default() += 1;
            });
        }
        if let Some(f) = Option::clone(&self.client.failure.get()) {
            return Err(error(f));
        }
        let (delivery, lazy) = (delivery(&op), boundary(&op));
        let frame = self
            .client
            .request_frame(self.client.next.fetch_add(1, Ordering::Relaxed), op);
        if lazy {
            return self
                .client
                .outgoing
                .send(Outgoing::Boundary(frame))
                .map_err(|_| error(LOCAL_CLOSED));
        }
        self.client.dispatch((frame, None), delivery, None)
    }
    fn detach_turn(
        &self,
        session_id: &str,
        factory: &mut (dyn FnMut(&str) -> Box<dyn CodeModeObserver> + Send),
    ) -> Result<(), HostError> {
        let generation = self
            .client
            .turns
            .read(|t| t.get(session_id).copied())
            .unwrap_or(0);
        for ((sid, origin), state) in self.client.callbacks.get().iter() {
            if sid == session_id && state.generation == generation {
                state.observer.attach(factory(origin));
            }
        }
        self.notify(Op::DetachTurn {
            session_id: session_id.into(),
        })
    }
}
