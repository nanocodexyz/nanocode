use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};

use nanocode_platform::{Duration, Instant};
use nanocode_sync::{
    Atom, Signal, Slot,
    future::{AbortHandle, Abortable, select_all},
    mpsc, oneshot, watch,
};
use nanocode_tool_contracts::{RunningTask, ToolOutputBody, ToolOutputContent};
use serde_json::{Map, Value, json};

use super::{
    Answers, HandCapability, HandEnvironment, HandHostInfo, HandPermission, LOCAL_TOOLS_UNKNOWN,
    NOT_RECEIVED, PeerOperation, REQUEST_IN_USE, RemoteContext, RemoteFrame as Frame,
    RemoteOperation as Op, SentCalls, asked_key,
    compact::{FastCallEncode, encode_call_reply_fast},
    encode_output, output_from_wire,
};
use crate::{
    Tool, ToolContext, ToolDefinition, ToolInput, ToolOutput,
    embedded::{
        CodeModeExecution, CodeModeHostError, CodeModeObserver, CodeModeUpdate, HandCalls,
        HostFuture, JobNotices, OwnedToolContext,
    },
};

pub const BRAIN_DISCONNECTED: &str = "the hand is not connected to its brain";
pub const CALL_CANCELLED: &str = "the call or its session was cancelled while it ran; its outcome is unknown and it was not retried";

const CALLBACK_DROPPED: &str = "the hand's connection to its brain dropped while the callback ran; its outcome is unknown and it was not retried";
const NO_CELLS: &str = "this hand has no cells for the session: it restarted or reconnected since the cell started, so the cell's outcome is unknown";
const DEFAULT_CALLBACK_HOLD: Duration = Duration::from_secs(60);
const MAX_BUFFERED_FRAMES: usize = 1024;
const BACKLOG_OVERFLOWED: &str = "the hand held more frames for its brain than it can buffer while the link was down; it starts a new runtime, so the brain reports the old one's outcomes as unknown";
const WORK_PUBLISH_DELAY: Duration = Duration::from_millis(10);

fn error(v: impl std::fmt::Display) -> CodeModeHostError {
    CodeModeHostError::new(v.to_string())
}

pub trait HandCapabilities: Send + Sync + 'static {
    fn capabilities(&self) -> HostFuture<'_, Vec<HandCapability>>;
    fn request<'a>(
        &'a self,
        name: &'a str,
        reason: &'a str,
    ) -> HostFuture<'a, Result<HandPermission, String>>;
}

pub type HostInfoSource = Arc<dyn Fn() -> HostFuture<'static, HandHostInfo> + Send + Sync>;

#[derive(Clone, Default)]
pub struct ExecutorOptions {
    pub name: Option<String>,
    pub runtime_id: Option<String>,
    pub callback_timeout: Option<Duration>,
    pub callback_hold: Option<Duration>,
    pub device: Option<Arc<dyn HandCapabilities>>,
    pub tools_only: bool,
    pub environment: Option<HandEnvironment>,
    pub moves: bool,
    pub version: Option<String>,
    pub host_info: Option<HostInfoSource>,
}

pub trait HandHost: Send + Sync + 'static {
    fn definitions(&self) -> HostFuture<'_, Vec<ToolDefinition>>;
    fn workspace(&self) -> Option<String>;
    fn selects_tools(&self) -> bool;
    fn open(
        &self,
        session_id: &str,
        excluded: Vec<String>,
        brain: HandBrain,
    ) -> Result<Arc<dyn HandSession>, CodeModeHostError>;
    fn end_turn<'a>(
        &'a self,
        session_id: &'a str,
        turn_id: &'a str,
        hook_event_name: &'a str,
    ) -> HostFuture<'a, ()>;
    fn spawn(&self, task: HostFuture<'static, ()>);
    fn environment(&self) -> Option<HandEnvironment> {
        None
    }
    fn runs_cells(&self) -> bool {
        true
    }
    fn capabilities(&self) -> HostFuture<'_, Vec<HandCapability>> {
        Box::pin(async { Vec::new() })
    }
    fn request_capability<'a>(
        &'a self,
        name: &'a str,
        _reason: &'a str,
    ) -> HostFuture<'a, Result<HandPermission, String>> {
        Box::pin(async move { Err(format!("this hand offers no capability named `{name}`")) })
    }
    fn peer(&self, _operation: PeerOperation) -> HostFuture<'_, Result<Value, CodeModeHostError>> {
        Box::pin(async {
            Err(CodeModeHostError::new(
                "this hand does not support peer file transfer",
            ))
        })
    }
}

async fn listed(
    host: &Arc<dyn HandHost>,
    device: Option<&Arc<dyn HandCapabilities>>,
) -> Vec<HandCapability> {
    let mut caps = host.capabilities().await;
    if let Some(d) = device {
        caps.extend(d.capabilities().await);
    }
    caps
}

pub type DetachedObservers<'a> = &'a mut (dyn FnMut(&str) -> Box<dyn CodeModeObserver> + Send);

pub trait HandSession: Send + Sync + 'static {
    fn execute<'a>(
        &'a self,
        source: &'a str,
        context: OwnedToolContext,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>>;
    fn wait<'a>(
        &'a self,
        input: &'a str,
        context: OwnedToolContext,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>>;
    fn call<'a>(
        &'a self,
        name: &'a str,
        input: Value,
        context: OwnedToolContext,
    ) -> HostFuture<'a, ToolOutput>;
    fn cancel<'a>(&'a self, observer: &'a mut dyn CodeModeObserver) -> HostFuture<'a, ()>;
    fn cancel_turn<'a>(&'a self, observer: &'a mut dyn CodeModeObserver) -> HostFuture<'a, ()>;
    fn detach_turn<'a>(&'a self, observers: DetachedObservers<'a>) -> HostFuture<'a, ()>;
    fn begin_turn(&self);
    fn preempt(&self) -> HostFuture<'_, ()>;
    fn settle_preempt(&self);
    fn running_tasks(&self) -> Vec<RunningTask> {
        Vec::new()
    }
    fn notices<'a>(&'a self, _session_id: &'a str, _wait: Duration) -> HostFuture<'a, JobNotices> {
        Box::pin(std::future::ready(JobNotices::default()))
    }
    fn close(&self) -> HostFuture<'_, ()>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BusyKind {
    Cell,
    Call,
    Task,
    Request,
    Reply,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BusyItem {
    pub kind: BusyKind,
    pub id: String,
    pub label: String,
    pub session_id: Option<String>,
    pub silent_for: Duration,
}

impl BusyItem {
    fn task(t: RunningTask, sid: Option<&str>) -> Self {
        Self {
            kind: BusyKind::Task,
            id: t.id,
            label: t.label,
            session_id: sid.map(str::to_owned),
            silent_for: t.silent_for,
        }
    }
}

#[derive(Clone)]
pub struct HandActivity {
    shared: Arc<ActivityShared>,
}

struct ActivityShared {
    draining: AtomicBool,
    busy: watch::Sender<usize>,
    tools: Vec<Weak<dyn Tool>>,
    boards: Atom<Vec<Arc<Board>>>,
    runtime: Atom<Option<String>>,
}

impl Default for HandActivity {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

impl HandActivity {
    #[must_use]
    pub fn new(tools: Vec<Weak<dyn Tool>>) -> Self {
        Self {
            shared: Arc::new(ActivityShared {
                draining: AtomicBool::new(false),
                busy: watch::channel(0).0,
                tools,
                boards: Atom::default(),
                runtime: Atom::default(),
            }),
        }
    }

    #[must_use]
    pub fn runtime(&self) -> Option<String> {
        Option::clone(&self.shared.runtime.get())
    }

    #[must_use]
    pub fn busy(&self) -> bool {
        *self.shared.busy.borrow() > 0
    }

    #[must_use]
    pub fn items(&self) -> Vec<BusyItem> {
        let mut items = Vec::new();
        for board in self.shared.boards.get().iter() {
            board.items(&mut items);
        }
        for tool in self.shared.tools.iter().filter_map(Weak::upgrade) {
            items.extend(
                tool.running_tasks()
                    .into_iter()
                    .map(|t| BusyItem::task(t, None)),
            );
        }
        items
    }

    pub async fn idle(&self) {
        let _ = self.shared.busy.subscribe().wait_for(|b| *b == 0).await;
    }

    pub fn drain(&self) {
        self.shared.draining.store(true, Ordering::Release);
    }

    pub fn undrain(&self) {
        self.shared.draining.store(false, Ordering::Release);
    }

    fn report(&self, was: bool, now: bool) {
        if was != now {
            self.shared
                .busy
                .send_modify(|b| *b = if now { *b + 1 } else { *b - 1 });
        }
    }
}

struct LastActivity(Instant, AtomicU64);

impl LastActivity {
    fn new() -> Self {
        Self(Instant::now(), AtomicU64::new(0))
    }
    fn touch(&self) {
        self.1.store(
            u64::try_from(self.0.elapsed().as_micros()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }
    fn silent_for(&self) -> Duration {
        self.0
            .elapsed()
            .saturating_sub(Duration::from_micros(self.1.load(Ordering::Relaxed)))
    }
}

#[derive(Clone, Default)]
struct Cancel(Arc<(Signal, Option<Cancel>)>);

impl Cancel {
    fn child(&self) -> Self {
        Self(Arc::new((Signal::new(), Some(self.clone()))))
    }
    fn cancel(&self) {
        self.0.0.fire();
    }
    async fn cancelled(&self) {
        let mut waits = Vec::new();
        let mut cur = Some(self);
        while let Some(c) = cur {
            waits.push(Box::pin(c.0.0.wait()));
            cur = c.0.1.as_ref();
        }
        select_all(waits).await;
    }
}

#[derive(Clone)]
enum OutboundWire {
    Owned(mpsc::UnboundedSender<String>),
    Shared(mpsc::UnboundedSender<Arc<String>>),
}

impl OutboundWire {
    fn send_owned(&self, text: String) -> Result<(), (String, CodeModeHostError)> {
        match self {
            Self::Owned(w) => w.send(text).map_err(|e| {
                let err = error(&e);
                (e.0, err)
            }),
            Self::Shared(w) => w.send(Arc::new(text)).map_err(|e| {
                let err = error(&e);
                (
                    Arc::try_unwrap(e.0).unwrap_or_else(|s| String::clone(&s)),
                    err,
                )
            }),
        }
    }

    fn send_shared(&self, text: Arc<String>) -> Result<(), CodeModeHostError> {
        match self {
            Self::Owned(w) => w.send(String::clone(&text)).map_err(error),
            Self::Shared(w) => w.send(text).map_err(error),
        }
    }
}

#[derive(Clone)]
struct Outgoing {
    wire: Arc<Atom<Option<OutboundWire>>>,
    limit: Arc<AtomicUsize>,
    backlog: Arc<Atom<VecDeque<Arc<String>>>>,
    flushing: Arc<AtomicBool>,
    resumed: Arc<AtomicBool>,
    lost: Arc<AtomicBool>,
    epoch: Arc<AtomicU64>,
}

impl Outgoing {
    fn new() -> Self {
        Self {
            wire: Arc::default(),
            limit: Arc::new(AtomicUsize::new(usize::MAX)),
            backlog: Arc::default(),
            flushing: Arc::default(),
            resumed: Arc::default(),
            lost: Arc::default(),
            epoch: Arc::default(),
        }
    }
    fn connect(&self, wire: OutboundWire) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.resumed.store(false, Ordering::SeqCst);
        self.wire.set(Some(wire));
    }
    fn clear_backlog(&self) {
        self.backlog.set(VecDeque::new());
        self.lost.store(false, Ordering::SeqCst);
    }
    fn overflowed(&self) {
        self.lost.store(true, Ordering::SeqCst);
        self.backlog.set(VecDeque::new());
    }
    fn queue(&self, text: String) {
        if self.lost.load(Ordering::SeqCst) {
            return;
        }
        let text = if self.backlog.read(VecDeque::is_empty) && !self.flushing.load(Ordering::SeqCst)
        {
            match self.offer(text) {
                Ok(()) => return,
                Err((t, _)) => t,
            }
        } else {
            text
        };
        let text = Arc::new(text);
        if !self.backlog.update(|b| {
            (b.len() < MAX_BUFFERED_FRAMES)
                .then(|| b.push_back(Arc::clone(&text)))
                .is_some()
        }) {
            self.overflowed();
            return;
        }
        if self.resumed.load(Ordering::SeqCst) && self.claim() {
            let _ = self.drain();
        }
    }
    fn claim(&self) -> bool {
        self.flushing
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }
    fn flush(&self) -> Result<(), CodeModeHostError> {
        if self.lost.load(Ordering::SeqCst) {
            return Err(error(BACKLOG_OVERFLOWED));
        }
        self.resumed.store(true, Ordering::SeqCst);
        if self.claim() { self.drain() } else { Ok(()) }
    }
    fn drain(&self) -> Result<(), CodeModeHostError> {
        loop {
            let mut frames = self.backlog.update(std::mem::take).into_iter();
            while let Some(text) = frames.next() {
                let text = Arc::try_unwrap(text).unwrap_or_else(|s| String::clone(&s));
                if let Err((text, issue)) = self.offer(text) {
                    let unsent: VecDeque<_> =
                        std::iter::once(Arc::new(text)).chain(frames).collect();
                    if !self.backlog.update(|b| {
                        if unsent.len() + b.len() > MAX_BUFFERED_FRAMES {
                            return false;
                        }
                        let mut held = unsent.clone();
                        held.extend(b.iter().cloned());
                        *b = held;
                        true
                    }) {
                        self.overflowed();
                    }
                    self.flushing.store(false, Ordering::SeqCst);
                    return Err(issue);
                }
            }
            self.flushing.store(false, Ordering::SeqCst);
            if self.backlog.read(VecDeque::is_empty) || !self.claim() {
                return Ok(());
            }
        }
    }
    fn encode(&self, frame: &Frame) -> Result<String, CodeModeHostError> {
        let limit = self.limit.load(Ordering::Relaxed);
        frame
            .encode(limit)
            .or_else(|issue| fit_images(frame, limit).map(|(_, t)| t).ok_or(issue))
    }
    fn push(&self, text: String) -> Result<(), CodeModeHostError> {
        self.offer(text).map_err(|(_, e)| e)
    }
    fn push_shared(&self, text: Arc<String>) -> Result<(), CodeModeHostError> {
        match Option::clone(&self.wire.get()) {
            Some(w) => w.send_shared(text),
            None => Err(error(BRAIN_DISCONNECTED)),
        }
    }
    fn offer(&self, text: String) -> Result<(), (String, CodeModeHostError)> {
        match Option::clone(&self.wire.get()) {
            Some(w) => w.send_owned(text),
            None => Err((text, error(BRAIN_DISCONNECTED))),
        }
    }
    fn send(&self, frame: &Frame) -> Result<(), CodeModeHostError> {
        self.push(self.encode(frame)?)
    }
}

pub(super) fn fit_images(frame: &Frame, limit: usize) -> Option<(Frame, String)> {
    let bytes = serde_json::to_string(frame).ok()?.len();
    let fitted = |value: &Value| {
        let mut v = value.clone();
        shrink_images(&mut v, bytes, limit).then_some(v)
    };
    let frame = match frame {
        Frame::Reply {
            id,
            result: Ok(Some(v)),
        } => Frame::Reply {
            id: *id,
            result: Ok(Some(fitted(v)?)),
        },
        Frame::Update { id, update } => Frame::Update {
            id: *id,
            update: fitted(update)?,
        },
        Frame::DetachedUpdate {
            session_id,
            origin_call_id,
            update,
        } => Frame::DetachedUpdate {
            session_id: session_id.clone(),
            origin_call_id: origin_call_id.clone(),
            update: fitted(update)?,
        },
        Frame::CallbackResult { id, result: Ok(v) } => Frame::CallbackResult {
            id: *id,
            result: Ok(fitted(v)?),
        },
        _ => return None,
    };
    let text = frame.encode(limit).ok()?;
    Some((frame, text))
}

fn image_block_url(fields: &Map<String, Value>) -> Option<String> {
    (fields.get("type")?.as_str()? == "image").then_some(())?;
    Some(format!(
        "data:{};base64,{}",
        fields.get("mimeType")?.as_str()?,
        fields.get("data")?.as_str()?
    ))
}

fn image_data_urls<'a>(value: &'a Value, urls: &mut HashMap<Cow<'a, str>, usize>) {
    match value {
        Value::String(t) if t.starts_with("data:image/") && t.contains(";base64,") => {
            *urls.entry(Cow::Borrowed(t.as_str())).or_default() += 1;
        }
        Value::Array(items) => items.iter().for_each(|i| image_data_urls(i, urls)),
        Value::Object(fields) => match image_block_url(fields) {
            Some(url) => *urls.entry(Cow::Owned(url)).or_default() += 1,
            None => fields.values().for_each(|i| image_data_urls(i, urls)),
        },
        _ => {}
    }
}

fn replace_strings(value: &mut Value, reps: &HashMap<String, String>) {
    match value {
        Value::String(t) => {
            if let Some(rep) = reps.get(t.as_str()) {
                t.clone_from(rep);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|i| replace_strings(i, reps)),
        Value::Object(fields) => match image_block_url(fields) {
            Some(url) => {
                if let Some((mime, data)) = reps
                    .get(&url)
                    .and_then(|f| f.strip_prefix("data:")?.split_once(";base64,"))
                {
                    fields.insert("mimeType".into(), Value::from(mime));
                    fields.insert("data".into(), Value::from(data));
                }
            }
            None => fields.values_mut().for_each(|i| replace_strings(i, reps)),
        },
        _ => {}
    }
}

fn shrink_images(value: &mut Value, frame_bytes: usize, limit: usize) -> bool {
    let mut urls = HashMap::new();
    image_data_urls(value, &mut urls);
    let images: usize = urls.iter().map(|(u, c)| u.len().saturating_mul(*c)).sum();
    let Some(avail) = (images > 0)
        .then(|| limit.checked_sub(frame_bytes.saturating_sub(images)))
        .flatten()
    else {
        return false;
    };
    let reps: HashMap<_, _> = urls
        .keys()
        .filter_map(|url| {
            let share = usize::try_from(
                u128::try_from(avail).ok()? * u128::try_from(url.len()).ok()?
                    / u128::try_from(images).ok()?,
            )
            .ok()?;
            (url.len() > share).then(|| {
                (
                    url.to_string(),
                    nanocode_image::fit_data_url(url, share).unwrap_or_else(|_| url.to_string()),
                )
            })
        })
        .collect();
    replace_strings(value, &reps);
    true
}

fn unsent_update(update: &CodeModeUpdate<'_>, issue: &CodeModeHostError) -> Value {
    match update {
        CodeModeUpdate::NestedCallStarted { call_id, name, .. } => {
            json!({"call_id": call_id, "name": name, "input": Value::Null})
        }
        CodeModeUpdate::NestedCallCompleted(c) => json!({"completed": {
            "call_id": c.call_id, "name": c.name, "input": Value::Null,
            "output": format!("{issue}; the call's input and output were not sent"),
            "structured_result": Value::Null, "success": c.success,
            "started_after_ns": c.started_after_ns, "duration_ns": c.duration_ns,
            "metadata": Value::Null,
        }}),
        CodeModeUpdate::Notification(n) => {
            json!({"notification": {"call_id": n.call_id, "text": format!("{issue}; the notification was not sent")}})
        }
    }
}

fn status_line(execution: &CodeModeExecution) -> String {
    let header = match &execution.output {
        ToolOutputBody::Text(t) => Some(t.as_str()),
        ToolOutputBody::Content(items) => items.first().and_then(|i| match i {
            ToolOutputContent::InputText { text } => Some(text.as_str()),
            _ => None,
        }),
    };
    header
        .and_then(|h| h.lines().next())
        .unwrap_or("Script failed")
        .to_owned()
}

fn reply_text(
    outgoing: &Outgoing,
    id: u64,
    result: ReplyResult,
    status: Option<&str>,
) -> Result<String, CodeModeHostError> {
    let mut frame = Frame::Reply { id, result };
    let mut issue = match outgoing.encode(&frame) {
        Ok(text) => return Ok(text),
        Err(e) => e,
    };
    let (
        Frame::Reply {
            result: Ok(Some(Value::Object(exec))),
            ..
        },
        Some(status_str),
    ) = (&mut frame, status)
    else {
        return outgoing.encode(&Frame::Reply {
            id,
            result: Err(format!("{issue}; the result was not sent")),
        });
    };
    if let Some(Value::Array(calls)) = exec.get_mut("nested_calls") {
        for call in calls
            .iter_mut()
            .filter_map(Value::as_object_mut)
            .filter(|c| !c.contains_key("delivered"))
        {
            call.insert("input".into(), Value::Null);
            call.insert(
                "output".into(),
                Value::String(format!(
                    "{issue}; the call's input and output were not sent"
                )),
            );
            call.insert("structured_result".into(), Value::Null);
            call.insert("metadata".into(), Value::Null);
        }
    }
    if let Some(Value::Array(notes)) = exec.get_mut("notifications") {
        for n in notes.iter_mut() {
            if let Err(unsent) = outgoing.encode(&Frame::Update {
                id,
                update: json!({ "notification": n }),
            }) && let Some(fields) = n.as_object_mut()
            {
                fields.insert(
                    "text".into(),
                    Value::String(format!("{unsent}; the notification was not sent")),
                );
            }
        }
    }
    match outgoing.encode(&frame) {
        Ok(text) => return Ok(text),
        Err(next) => issue = next,
    }
    if let Some(text) = cut_output(outgoing, &mut frame) {
        return Ok(text);
    }
    if let Frame::Reply {
        result: Ok(Some(Value::Object(exec))),
        ..
    } = &mut frame
    {
        exec.insert(
            "output".into(),
            Value::String(format!(
                "{status_str}\nOutput:\n{issue}; the script's output was not sent"
            )),
        );
        exec.insert("success".into(), Value::Bool(false));
        exec.insert("notifications".into(), json!([]));
    }
    outgoing.encode(&frame)
}

#[doc(hidden)]
pub fn cut_output_for_sim(execution: Value, limit: usize) -> Option<Value> {
    let outgoing = Outgoing::new();
    outgoing.limit.store(limit, Ordering::Relaxed);
    let mut frame = Frame::Reply {
        id: 1,
        result: Ok(Some(execution)),
    };
    let encoded = cut_output(&outgoing, &mut frame)?;
    match serde_json::from_str::<Frame>(&encoded).ok()? {
        Frame::Reply {
            result: Ok(Some(v)),
            ..
        } => Some(v),
        _ => None,
    }
}

fn format_cut(whole: &str, keep: usize, omitted_media: usize, limit: usize) -> String {
    let (head, tail) = if keep >= whole.len() {
        (whole.len(), whole.len())
    } else {
        (
            whole.floor_char_boundary(keep / 2),
            whole.ceil_char_boundary(whole.len() - (keep - keep / 2)),
        )
    };
    let omitted = if omitted_media == 0 {
        String::new()
    } else {
        format!(" and {omitted_media} image, audio or file item(s)")
    };
    format!(
        "{}\n…[{} of this output's {} bytes{omitted} were cut here: the result exceeded the connection's max_frame_bytes policy of {limit} bytes. Print less, or write large results to a file and read the part you need.]…\n{}",
        &whole[..head],
        tail - head,
        whole.len(),
        &whole[tail..]
    )
}

fn shrink_output_loop(
    outgoing: &Outgoing,
    frame: &mut Frame,
    whole: &str,
    limit: usize,
    mut make_output: impl FnMut(usize) -> Value,
) -> Option<String> {
    let mut keep = whole.len();
    loop {
        let size = serde_json::to_string(frame).ok()?.len();
        if size <= limit {
            return outgoing.encode(frame).ok();
        }
        if keep == 0 {
            return None;
        }
        keep = keep.saturating_sub(size - limit);
        if let Frame::Reply {
            result: Ok(Some(Value::Object(exec))),
            ..
        } = frame
        {
            exec.insert("output".into(), make_output(keep));
        }
    }
}

fn cut_output(outgoing: &Outgoing, frame: &mut Frame) -> Option<String> {
    let limit = outgoing.limit.load(Ordering::Relaxed);
    let (whole, media_items) = match frame {
        Frame::Reply {
            result: Ok(Some(Value::Object(exec))),
            ..
        } => match exec.get("output")? {
            Value::String(t) => (t.clone(), Vec::new()),
            Value::Array(items) => {
                let (mut texts, mut media) = (Vec::new(), Vec::new());
                for item in items {
                    if let Some(t) = item.get("text").and_then(Value::as_str) {
                        texts.push(t);
                    } else {
                        media.push(item.clone());
                    }
                }
                (texts.join("\n"), media)
            }
            _ => return None,
        },
        _ => return None,
    };
    if !media_items.is_empty() && !whole.is_empty() {
        let res = shrink_output_loop(outgoing, frame, &whole, limit, |keep| {
            let mut out = Vec::with_capacity(1 + media_items.len());
            out.push(json!({"type": "input_text", "text": format_cut(&whole, keep, 0, limit)}));
            out.extend(media_items.iter().cloned());
            Value::Array(out)
        });
        if res.is_some() {
            return res;
        }
    }
    let media = media_items.len();
    if media > 0
        && let Frame::Reply {
            result: Ok(Some(Value::Object(exec))),
            ..
        } = frame
    {
        exec.insert(
            "output".into(),
            Value::String(format_cut(&whole, whole.len(), media, limit)),
        );
    }
    shrink_output_loop(outgoing, frame, &whole, limit, |keep| {
        Value::String(format_cut(&whole, keep, media, limit))
    })
}

fn origin(call_id: &str) -> &str {
    call_id.rsplit_once("/code-").map_or(call_id, |(o, _)| o)
}

struct Observer {
    id: u64,
    outgoing: Outgoing,
    catalog: CallbackCatalog,
    calls: SentCalls,
    extend_yield: bool,
}

impl CodeModeObserver for Observer {
    fn update(&mut self, update: CodeModeUpdate<'_>) {
        let cid = match &update {
            CodeModeUpdate::NestedCallStarted { call_id, .. } => *call_id,
            CodeModeUpdate::NestedCallCompleted(c) => &c.call_id,
            CodeModeUpdate::Notification(n) => &n.call_id,
        };
        self.catalog.touch(cid);
        self.calls
            .rebase(self.outgoing.epoch.load(Ordering::SeqCst));
        let frame = |u| Frame::Update {
            id: self.id,
            update: u,
        };
        let sent = match self.outgoing.encode(&frame(self.calls.update(&update))) {
            Ok(text) => self.outgoing.push(text).map(|()| true),
            Err(issue) => self
                .outgoing
                .send(&frame(unsent_update(&update, &issue)))
                .map(|()| false),
        };
        if matches!(sent, Ok(true)) {
            self.calls.sent(&update);
        }
    }

    fn yield_extended(&mut self, remaining: Duration) {
        if self.extend_yield {
            let ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
            let _ = self.outgoing.send(&Frame::Update {
                id: self.id,
                update: json!({ "await_ms": ms }),
            });
        }
    }
}

struct DetachedObserver {
    session_id: String,
    origin_call_id: String,
    outgoing: Outgoing,
    catalog: CallbackCatalog,
    calls: SentCalls,
}

impl CodeModeObserver for DetachedObserver {
    fn update(&mut self, update: CodeModeUpdate<'_>) {
        self.catalog.touch(&self.origin_call_id);
        self.calls
            .rebase(self.outgoing.epoch.load(Ordering::SeqCst));
        let frame = |u| Frame::DetachedUpdate {
            session_id: self.session_id.clone(),
            origin_call_id: self.origin_call_id.clone(),
            update: u,
        };
        if let Ok(text) = self
            .outgoing
            .encode(&frame(self.calls.update(&update)))
            .or_else(|e| self.outgoing.encode(&frame(unsent_update(&update, &e))))
        {
            self.outgoing.queue(text);
        }
    }
}

#[derive(Clone)]
struct PendingCallback {
    reply: Arc<Slot<oneshot::Sender<Result<Value, String>>>>,
    frame: Arc<str>,
    held: Arc<AtomicBool>,
}

struct CallbackBus {
    outgoing: Outgoing,
    pending: Atom<nanocode_sync::Map<u64, PendingCallback>>,
    next: AtomicU64,
    timeout: Option<Duration>,
    holding: AtomicBool,
    answers: Arc<Answers>,
}

impl CallbackBus {
    fn hold(&self) {
        self.pending.read(|p| {
            for e in p.values() {
                e.held.store(true, Ordering::SeqCst);
            }
        });
        self.holding.store(true, Ordering::SeqCst);
    }

    fn take_held(&self) -> Vec<String> {
        self.holding.store(false, Ordering::SeqCst);
        self.pending.read(|p| {
            let mut held: Vec<_> = p
                .iter()
                .filter(|(_, e)| e.held.swap(false, Ordering::SeqCst))
                .map(|(id, e)| (*id, e.frame.to_string()))
                .collect();
            held.sort_unstable_by_key(|(id, _)| *id);
            held.into_iter().map(|(_, f)| f).collect()
        })
    }

    fn fail_pending(&self) {
        self.holding.store(false, Ordering::SeqCst);
        for (_, e) in self.pending.update(std::mem::take) {
            if let Some(reply) = e.reply.take() {
                let _ = reply.send(Err(CALLBACK_DROPPED.into()));
            }
        }
    }

    fn answer(&self, id: u64, result: Result<Value, String>) {
        if let Some(reply) = self
            .pending
            .update(|p| p.remove(&id))
            .and_then(|e| e.reply.take())
        {
            let _ = reply.send(result);
        }
    }
}

struct CallbackPending(Arc<CallbackBus>, u64);

impl Drop for CallbackPending {
    fn drop(&mut self) {
        if self.0.pending.update(|p| p.remove(&self.1)).is_some() {
            let _ = self.0.outgoing.send(&Frame::CallbackCancel { id: self.1 });
        }
    }
}

async fn callback(
    bus: &Arc<CallbackBus>,
    name: String,
    input: Value,
    freeform: bool,
    context: RemoteContext,
    hand: Option<String>,
) -> Result<ToolOutput, CodeModeHostError> {
    let recorded = context.call_id.clone();
    let mut kept = input.clone();
    if let (Some(h), Value::Object(fields)) = (&hand, &mut kept) {
        fields.insert("hand".into(), Value::String(h.clone()));
    }
    let asked = (asked_key(&context.call_id), kept);
    let id = bus.next.fetch_add(1, Ordering::Relaxed);
    let text = bus
        .outgoing
        .encode(&Frame::Callback {
            id,
            name,
            input,
            freeform,
            context,
            hand,
        })
        .map_err(|e| error(format!("{e}; the call was not dispatched")))?;
    let (tx, rx) = oneshot::channel();
    let held = bus.outgoing.wire.get().is_none();
    let entry = PendingCallback {
        reply: Arc::new(Slot::new(Some(tx))),
        frame: Arc::from(text.as_str()),
        held: Arc::new(AtomicBool::new(held)),
    };
    bus.pending.update(|p| {
        p.insert(id, entry.clone());
    });
    let _pending = CallbackPending(Arc::clone(bus), id);
    if held {
        if !bus.holding.load(Ordering::SeqCst) {
            return Err(error(BRAIN_DISCONNECTED));
        }
    } else {
        bus.outgoing.push(text)?;
        bus.answers.keep(asked.0, asked.1);
    }
    let result = match bus.timeout {
        Some(d) => nanocode_platform::timeout(d, rx)
            .await
            .map_err(|_| error("brain callback deadline elapsed; outcome unknown"))?,
        None => rx.await,
    };
    let output = output_from_wire(result.map_err(error)?.map_err(error)?)?;
    bus.answers.record(recorded, &output);
    Ok(output)
}

struct CallbackTool {
    definition: ToolDefinition,
    bus: Arc<CallbackBus>,
}

impl Tool for CallbackTool {
    fn definition(&self) -> ToolDefinition {
        self.definition.clone()
    }

    fn execute<'life0, 'life1, 'async_trait>(
        &'life0 self,
        input: ToolInput,
        context: ToolContext<'life1>,
    ) -> HostFuture<'async_trait, nanocode_tool_contracts::ToolResult>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        let context = RemoteContext::from_context(context);
        Box::pin(async move {
            let (input, freeform) = match input {
                ToolInput::Function(raw) => (serde_json::from_str(raw.get())?, false),
                ToolInput::SharedFunction(raw) => (serde_json::from_str(raw.get())?, false),
                ToolInput::Freeform(text) => (Value::String(text), true),
            };
            callback(
                &self.bus,
                self.definition.name().into(),
                input,
                freeform,
                context,
                None,
            )
            .await
            .map_err(|e| e.to_string().into())
        })
    }
}

struct HandCallbacks {
    bus: Arc<CallbackBus>,
    name: Atom<Option<String>>,
}

impl HandCalls for HandCallbacks {
    fn here(&self, hand: &str) -> bool {
        self.name.read(|n| n.as_deref() == Some(hand))
    }

    fn call<'a>(
        &'a self,
        hand: &'a str,
        name: &'a str,
        input: Value,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, ToolOutput> {
        let context = RemoteContext::from_context(context);
        Box::pin(async move {
            callback(
                &self.bus,
                name.into(),
                input,
                false,
                context,
                Some(hand.into()),
            )
            .await
            .unwrap_or_else(|e| ToolOutput::error(e.to_string()))
        })
    }

    fn copy<'a>(
        &'a self,
        from_hand: Option<&'a str>,
        from_path: &'a str,
        to_hand: Option<&'a str>,
        to_path: &'a str,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, ToolOutput> {
        let context = RemoteContext::from_context(context);
        let here = Option::clone(&self.name.get());
        let input = json!({
            "from_hand": from_hand.map(str::to_owned).or_else(|| here.clone()),
            "from_path": from_path,
            "to_hand": to_hand.map(str::to_owned).or(here),
            "to_path": to_path,
        });
        Box::pin(async move {
            callback(
                &self.bus,
                crate::embedded::COPY_HOST_TOOL.into(),
                input,
                false,
                context,
                None,
            )
            .await
            .unwrap_or_else(|e| ToolOutput::error(e.to_string()))
        })
    }
}

#[derive(Clone)]
struct CallbackOrigin {
    id: String,
    label: String,
    activity: Arc<LastActivity>,
    turn: u64,
    definitions: Arc<[ToolDefinition]>,
}

#[derive(Clone, Default)]
struct CallbackCatalogState {
    turn: u64,
    origins: Vec<CallbackOrigin>,
    selected_tools: Option<Vec<String>>,
}

#[derive(Clone)]
struct CallbackCatalog {
    session_id: Arc<str>,
    state: Arc<Atom<CallbackCatalogState>>,
    bus: Arc<CallbackBus>,
}

impl CallbackCatalog {
    fn register(
        &self,
        origin: &str,
        label: &str,
        definitions: Vec<ToolDefinition>,
    ) -> Result<(), CodeModeHostError> {
        let activity = Arc::new(LastActivity::new());
        let definitions: Arc<[ToolDefinition]> = Arc::from(definitions);
        self.state.modify(|s| {
            if s.origins.iter().any(|e| e.id == origin) {
                return Err(error("callback origin is already active"));
            }
            let turn = s.turn;
            s.origins.push(CallbackOrigin {
                id: origin.into(),
                label: label.into(),
                activity: Arc::clone(&activity),
                turn,
                definitions: Arc::clone(&definitions),
            });
            Ok(())
        })
    }

    fn touch(&self, call_id: &str) {
        let origin = origin(call_id);
        self.state.read(|s| {
            if let Some(e) = s.origins.iter().find(|e| e.id == origin) {
                e.activity.touch();
            }
        });
    }

    fn forget(&self, origin: &str) -> bool {
        self.bus.answers.forget(&format!("{origin}/"));
        self.state
            .try_update(|s| {
                let idx = s.origins.iter().position(|e| e.id == origin)?;
                s.origins.remove(idx);
                Some(())
            })
            .is_some()
    }

    fn finish(&self, origin: &str) {
        if self.forget(origin)
            && let Ok(text) = self.bus.outgoing.encode(&Frame::DetachedComplete {
                session_id: self.session_id.to_string(),
                origin_call_id: origin.into(),
            })
        {
            self.bus.outgoing.queue(text);
        }
    }

    fn finish_turn(&self, turn: Option<u64>) {
        let origins: Vec<_> = self.state.read(|s| {
            s.origins
                .iter()
                .filter(|e| turn.is_none_or(|t| e.turn == t))
                .map(|e| e.id.clone())
                .collect()
        });
        for origin in origins {
            self.finish(&origin);
        }
    }
}

#[derive(Clone)]
pub struct HandBrain {
    catalog: CallbackCatalog,
    hands: Arc<HandCallbacks>,
}

impl HandBrain {
    #[must_use]
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        let mut names = HashSet::new();
        self.catalog
            .state
            .get()
            .origins
            .iter()
            .rev()
            .flat_map(|e| e.definitions.iter())
            .filter(|d| names.insert(d.name().to_owned()))
            .cloned()
            .collect()
    }

    #[must_use]
    pub fn tools(&self, call_id: &str) -> Vec<Arc<dyn Tool>> {
        let origin = origin(call_id);
        self.catalog.state.read(|s| {
            s.origins
                .iter()
                .find(|e| e.id == origin)
                .map(|e| {
                    e.definitions
                        .iter()
                        .map(|d| {
                            Arc::new(CallbackTool {
                                definition: d.clone(),
                                bus: Arc::clone(&self.catalog.bus),
                            }) as Arc<dyn Tool>
                        })
                        .collect()
                })
                .unwrap_or_default()
        })
    }

    pub async fn execute(
        &self,
        name: &str,
        input: Value,
        context: ToolContext<'_>,
    ) -> Option<ToolOutput> {
        let origin = origin(context.call_id());
        let def = self.catalog.state.read(|s| {
            s.origins
                .iter()
                .find(|e| e.id == origin)?
                .definitions
                .iter()
                .find(|d| d.name() == name)
                .cloned()
        })?;
        let freeform = matches!(def, ToolDefinition::Custom { .. });
        if freeform && !input.is_string() {
            return Some(ToolOutput::error("custom callback input must be a string"));
        }
        Some(
            callback(
                &self.catalog.bus,
                def.name().into(),
                input,
                freeform,
                RemoteContext::from_context(context),
                None,
            )
            .await
            .unwrap_or_else(|e| ToolOutput::error(e.to_string())),
        )
    }

    #[must_use]
    pub fn hand_calls(&self) -> Arc<dyn HandCalls> {
        self.hands.clone()
    }
}

struct OriginGuard(CallbackCatalog, String, bool);

impl Drop for OriginGuard {
    fn drop(&mut self) {
        if !self.2 {
            self.0.finish(&self.1);
        }
    }
}

type ReplyResult = Result<Option<Value>, String>;

enum LiveReply {
    Encoded(String),
    Result(ReplyResult),
}

type FullReply = Box<(CodeModeExecution, Option<String>)>;

enum RetainedText {
    Ready(Arc<String>),
    Lazy(Option<FullReply>),
}

impl RetainedText {
    fn text(&mut self, outgoing: &Outgoing, id: u64) -> Result<Arc<String>, CodeModeHostError> {
        match self {
            Self::Ready(t) => Ok(Arc::clone(t)),
            Self::Lazy(slot) => {
                let (exec, status) = *slot.take().expect("lazy retained reply populated");
                let text = Arc::new(reply_text(
                    outgoing,
                    id,
                    Ok(Some(SentCalls::new().encode(&exec))),
                    status.as_deref(),
                )?);
                *self = Self::Ready(Arc::clone(&text));
                Ok(text)
            }
        }
    }
}

struct Done {
    id: u64,
    live: LiveReply,
    full: Option<FullReply>,
    status: Option<String>,
}

struct Running {
    resumable: bool,
    connection: u64,
    work: Arc<Pending>,
    cancel: Option<Cancel>,
}

#[derive(Clone)]
struct Pending {
    kind: BusyKind,
    id: String,
    label: String,
    session_id: String,
    since: Instant,
}

impl Pending {
    fn new(id: u64, op: &Op) -> Self {
        let req = |label: &str, sid: &str| {
            (
                BusyKind::Request,
                id.to_string(),
                label.to_owned(),
                sid.to_owned(),
            )
        };
        let (kind, id, label, session_id) = match op {
            Op::Execute {
                source, context, ..
            } => (
                BusyKind::Cell,
                context.call_id.clone(),
                source
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty() && !l.starts_with("// @exec:"))
                    .unwrap_or_default()
                    .to_owned(),
                context.session_id.clone(),
            ),
            Op::Call { name, context, .. } => (
                BusyKind::Call,
                context.call_id.clone(),
                name.clone(),
                context.session_id.clone(),
            ),
            Op::Wait { context, .. } => req("wait", &context.session_id),
            Op::DetachTurn { session_id } => req("detach turn", session_id),
            Op::CancelTurn { session_id, .. } => req("cancel turn", session_id),
            Op::Cancel { session_id } => req("cancel", session_id),
            Op::CancelCall { session_id, .. } => req("cancel call", session_id),
            Op::BeginTurn { session_id } => req("begin turn", session_id),
            Op::Preempt { session_id } => req("preempt", session_id),
            Op::SettlePreempt { session_id } => req("settle preempt", session_id),
            Op::EndTurn { session_id, .. } => req("end turn", session_id),
            Op::Notices { session_id, .. } => req("notices", session_id),
            Op::Capabilities => req("capabilities", ""),
            Op::RequestCapability { name, .. } => req(name, ""),
            Op::HostInfo => req("host info", ""),
            Op::Peer { .. } => req("peer", ""),
        };
        Self {
            kind,
            id,
            label,
            session_id,
            since: Instant::now(),
        }
    }

    fn item(&self) -> BusyItem {
        BusyItem {
            kind: self.kind,
            id: self.id.clone(),
            label: self.label.clone(),
            session_id: Some(self.session_id.clone()),
            silent_for: self.since.elapsed(),
        }
    }
}

type Session = (Arc<dyn HandSession>, CallbackCatalog);
type Listing = (String, Arc<dyn HandSession>, CallbackCatalog);

#[derive(Default)]
struct Board {
    sessions: Atom<Vec<Listing>>,
    work: Atom<Vec<Arc<Pending>>>,
}

impl Board {
    fn items(&self, items: &mut Vec<BusyItem>) {
        for (sid, session, catalog) in self.sessions.get().iter() {
            catalog.state.read(|s| {
                items.extend(s.origins.iter().map(|o| BusyItem {
                    kind: BusyKind::Cell,
                    id: o.id.clone(),
                    label: o.label.clone(),
                    session_id: Some(sid.clone()),
                    silent_for: o.activity.silent_for(),
                }));
            });
            items.extend(
                session
                    .running_tasks()
                    .into_iter()
                    .map(|t| BusyItem::task(t, Some(sid))),
            );
        }
        for work in self.work.get().iter() {
            let listed = work.kind == BusyKind::Cell
                && items.iter().any(|i| {
                    i.kind == BusyKind::Cell
                        && i.id == work.id
                        && i.session_id.as_deref() == Some(work.session_id.as_str())
                });
            if !listed {
                items.push(work.item());
            }
        }
    }
}

enum Event {
    Catalog(
        usize,
        Option<String>,
        oneshot::Sender<Result<String, CodeModeHostError>>,
    ),
    Digest(oneshot::Sender<Result<String, CodeModeHostError>>),
    Connect(Link, bool),
    Promote(u64),
    Frame(u64, Frame),
    Closed(u64, oneshot::Sender<()>),
    Reset(oneshot::Sender<()>),
}

struct Link {
    connection: u64,
    wire: OutboundWire,
    max_frame_bytes: usize,
    ended: oneshot::Sender<CodeModeHostError>,
    moved: oneshot::Sender<()>,
}

pub struct HandConnection {
    pub id: u64,
    pub failed: oneshot::Receiver<CodeModeHostError>,
    pub moved: oneshot::Receiver<()>,
}

#[derive(Clone)]
pub struct HandCore {
    events: mpsc::UnboundedSender<Event>,
    connections: Arc<AtomicU64>,
}

impl HandCore {
    pub fn new(
        host: Arc<dyn HandHost>,
        options: ExecutorOptions,
        activity: HandActivity,
    ) -> (Self, HostFuture<'static, ()>) {
        let (events, inbox) = mpsc::unbounded_channel();
        let state = State::new(host, options, activity);
        (
            Self {
                events,
                connections: Arc::default(),
            },
            Box::pin(drive(state, inbox)),
        )
    }

    async fn ask<T>(
        &self,
        make: impl FnOnce(oneshot::Sender<Result<T, CodeModeHostError>>) -> Event,
    ) -> Result<T, CodeModeHostError> {
        let (tx, rx) = oneshot::channel();
        self.events
            .send(make(tx))
            .map_err(|_| error("the hand stopped"))?;
        rx.await.map_err(|_| error("the hand stopped"))?
    }

    async fn sync(&self, make: impl FnOnce(oneshot::Sender<()>) -> Event) {
        let (tx, rx) = oneshot::channel();
        if self.events.send(make(tx)).is_ok() {
            let _ = rx.await;
        }
    }

    pub async fn catalog(&self, max_frame_bytes: usize) -> Result<String, CodeModeHostError> {
        self.held_catalog(max_frame_bytes, None).await
    }

    pub async fn held_catalog(
        &self,
        max_frame_bytes: usize,
        held: Option<String>,
    ) -> Result<String, CodeModeHostError> {
        self.ask(|r| Event::Catalog(max_frame_bytes, held, r)).await
    }

    pub async fn catalog_digest(&self) -> Result<String, CodeModeHostError> {
        self.ask(Event::Digest).await
    }

    #[must_use]
    pub fn connect(
        &self,
        wire: mpsc::UnboundedSender<String>,
        max_frame_bytes: usize,
    ) -> HandConnection {
        self.link(OutboundWire::Owned(wire), max_frame_bytes, false)
    }

    #[must_use]
    pub fn connect_shared(
        &self,
        wire: mpsc::UnboundedSender<Arc<String>>,
        max_frame_bytes: usize,
    ) -> HandConnection {
        self.link(OutboundWire::Shared(wire), max_frame_bytes, false)
    }

    #[must_use]
    pub fn standby(
        &self,
        wire: mpsc::UnboundedSender<String>,
        max_frame_bytes: usize,
    ) -> HandConnection {
        self.link(OutboundWire::Owned(wire), max_frame_bytes, true)
    }

    #[must_use]
    pub fn standby_shared(
        &self,
        wire: mpsc::UnboundedSender<Arc<String>>,
        max_frame_bytes: usize,
    ) -> HandConnection {
        self.link(OutboundWire::Shared(wire), max_frame_bytes, true)
    }

    fn link(&self, wire: OutboundWire, max_frame_bytes: usize, standby: bool) -> HandConnection {
        let id = self.connections.fetch_add(1, Ordering::Relaxed) + 1;
        let (ended, failed) = oneshot::channel();
        let (moved, moving) = oneshot::channel();
        let _ = self.events.send(Event::Connect(
            Link {
                connection: id,
                wire,
                max_frame_bytes,
                ended,
                moved,
            },
            standby,
        ));
        HandConnection {
            id,
            failed,
            moved: moving,
        }
    }

    pub fn promote(&self, connection: u64) {
        let _ = self.events.send(Event::Promote(connection));
    }

    pub fn receive(&self, connection: u64, frame: Frame) {
        let _ = self.events.send(Event::Frame(connection, frame));
    }

    pub async fn closed(&self, connection: u64) {
        self.sync(|r| Event::Closed(connection, r)).await;
    }

    pub async fn reset(&self) {
        self.sync(Event::Reset).await;
    }
}

async fn drive(mut state: State, mut inbox: mpsc::UnboundedReceiver<Event>) {
    loop {
        state.publish();
        nanocode_sync::select! {
            Some(done) = state.results.recv() => {
                if let Err(issue) = state.deliver(done) {
                    nanocode_trace::error!(%issue, "remote reply could not be encoded");
                }
            },
            () = async {
                match &mut state.work_due {
                    Some(s) => s.as_mut().await,
                    None => std::future::pending().await,
                }
            } => state.publish_work(),
            event = inbox.recv() => match event {
                Some(ev) => state.event(ev).await,
                None => break,
            },
        }
    }
    state.reset().await;
}

struct State {
    host: Arc<dyn HandHost>,
    options: ExecutorOptions,
    definitions: Option<Vec<ToolDefinition>>,
    outgoing: Outgoing,
    bus: Arc<CallbackBus>,
    callbacks: Arc<HandCallbacks>,
    sessions: HashMap<String, Session>,
    tasks: HashMap<u64, AbortHandle>,
    finished: mpsc::UnboundedSender<Done>,
    results: mpsc::UnboundedReceiver<Done>,
    running: HashMap<u64, Running>,
    calls: HashMap<String, Cancel>,
    turn_calls: HashMap<(String, String), Cancel>,
    retained: HashMap<u64, (RetainedText, Arc<Pending>)>,
    brain_tools: HashMap<String, Vec<ToolDefinition>>,
    earlier_brain_tools: HashMap<String, Vec<ToolDefinition>>,
    connection: u64,
    ended: Option<oneshot::Sender<CodeModeHostError>>,
    moving: Option<oneshot::Sender<()>>,
    standby: Option<Link>,
    resumable: bool,
    activity: HandActivity,
    board: Arc<Board>,
    work_due: Option<HostFuture<'static, ()>>,
    busy: bool,
    hold: Option<AbortHandle>,
}

impl State {
    fn new(host: Arc<dyn HandHost>, options: ExecutorOptions, activity: HandActivity) -> Self {
        let outgoing = Outgoing::new();
        let bus = Arc::new(CallbackBus {
            outgoing: outgoing.clone(),
            pending: Atom::default(),
            next: AtomicU64::new(0),
            timeout: options.callback_timeout,
            holding: AtomicBool::new(false),
            answers: Arc::default(),
        });
        let callbacks = Arc::new(HandCallbacks {
            bus: Arc::clone(&bus),
            name: Atom::new(options.name.clone()),
        });
        let (finished, results) = mpsc::unbounded_channel();
        let board = Arc::<Board>::default();
        activity
            .shared
            .boards
            .update(|b| b.push(Arc::clone(&board)));
        Self {
            host,
            options,
            definitions: None,
            outgoing,
            bus,
            callbacks,
            sessions: HashMap::new(),
            tasks: HashMap::new(),
            finished,
            results,
            running: HashMap::new(),
            calls: HashMap::new(),
            turn_calls: HashMap::new(),
            retained: HashMap::new(),
            brain_tools: HashMap::new(),
            earlier_brain_tools: HashMap::new(),
            connection: 0,
            ended: None,
            moving: None,
            standby: None,
            resumable: false,
            activity,
            board,
            work_due: None,
            busy: false,
            hold: None,
        }
    }

    async fn event(&mut self, event: Event) {
        match event {
            Event::Catalog(max, held, reply) => {
                let _ = reply.send(self.catalog(max, held).await);
            }
            Event::Digest(reply) => {
                let _ = reply.send(super::catalog_digest(&self.definitions().await));
            }
            Event::Connect(link, true) => self.standby = Some(link),
            Event::Connect(link, false) => self.attach(link),
            Event::Promote(conn) => {
                self.promote(conn);
            }
            Event::Frame(conn, frame) => {
                if conn != self.connection && !self.promote(conn) {
                    return;
                }
                if let Err(issue) = self.frame(frame).await
                    && let Some(ended) = self.ended.take()
                {
                    self.outgoing.wire.set(None);
                    let _ = ended.send(issue);
                }
            }
            Event::Closed(conn, reply) => {
                if self.standby.as_ref().is_some_and(|l| l.connection == conn) {
                    self.standby = None;
                } else if conn == self.connection {
                    self.ended = None;
                    self.disconnected();
                    if !self.resumable {
                        self.reset().await;
                    }
                    self.publish();
                }
                let _ = reply.send(());
            }
            Event::Reset(reply) => {
                self.reset().await;
                let _ = reply.send(());
            }
        }
    }

    fn attach(&mut self, link: Link) {
        self.connection = link.connection;
        self.ended = Some(link.ended);
        self.moving = Some(link.moved);
        self.outgoing
            .limit
            .store(link.max_frame_bytes, Ordering::Relaxed);
        self.outgoing.connect(link.wire);
        self.earlier_brain_tools = std::mem::take(&mut self.brain_tools);
    }

    fn promote(&mut self, conn: u64) -> bool {
        let Some(link) = self.standby.take_if(|l| l.connection == conn) else {
            return false;
        };
        if self.ended.take().is_some() {
            self.disconnected();
        }
        self.attach(link);
        self.publish();
        true
    }

    async fn catalog(
        &mut self,
        max_frame_bytes: usize,
        held: Option<String>,
    ) -> Result<String, CodeModeHostError> {
        if self.outgoing.lost.load(Ordering::SeqCst) {
            self.reset().await;
            if self.options.runtime_id.is_some() {
                self.options.runtime_id = Some(nanocode_platform::uuid_v4().to_string());
            }
        }
        self.activity
            .shared
            .runtime
            .set(self.options.runtime_id.clone());
        let mut capabilities = listed(&self.host, self.options.device.as_ref()).await;
        if self.options.moves {
            capabilities.push(super::move_capability());
        }
        let frame = Frame::Catalog {
            definitions: if held.is_some() {
                Vec::new()
            } else {
                self.definitions().await
            },
            name: self.options.name.clone(),
            workspace: self.host.workspace(),
            runtime_id: self.options.runtime_id.clone(),
            max_frame_bytes: Some(max_frame_bytes),
            resumable: self.options.runtime_id.is_some(),
            tool_selection: self.host.selects_tools(),
            cancels_calls: true,
            caches_local_tools: true,
            job_notices: true,
            environment: self
                .options
                .environment
                .clone()
                .or_else(|| self.host.environment()),
            capabilities,
            tools_only: self.options.tools_only || !self.host.runs_cells(),
            version: self.options.version.clone(),
            host: match &self.options.host_info {
                Some(src) => Some(src().await),
                None => None,
            },
        };
        match held {
            Some(hash) => super::bodiless_catalog(&frame, &hash, max_frame_bytes),
            None => frame.encode(max_frame_bytes),
        }
    }

    async fn definitions(&mut self) -> Vec<ToolDefinition> {
        if let Some(defs) = &self.definitions {
            return defs.clone();
        }
        let defs = self.host.definitions().await;
        self.definitions = Some(defs.clone());
        defs
    }

    fn spawn(&mut self, id: u64, task: HostFuture<'static, ()>) {
        let (handle, reg) = AbortHandle::new_pair();
        self.tasks.insert(id, handle);
        self.host.spawn(Box::pin(async move {
            let _ = Abortable::new(task, reg).await;
        }));
    }

    fn work_changed(&mut self) {
        if self.work_due.is_none() {
            self.work_due = Some(Box::pin(nanocode_platform::sleep(WORK_PUBLISH_DELAY)));
        }
    }

    fn publish_work(&mut self) {
        self.work_due = None;
        let items: Vec<_> = self
            .running
            .values()
            .map(|r| Arc::clone(&r.work))
            .chain(self.retained.values().map(|(_, w)| Arc::clone(w)))
            .collect();
        self.board.work.set(items);
    }

    fn publish_sessions(&self) {
        self.board.sessions.set(
            self.sessions
                .iter()
                .map(|(id, (s, c))| (id.clone(), Arc::clone(s), c.clone()))
                .collect(),
        );
    }

    fn publish(&mut self) {
        let busy = !self.running.is_empty()
            || !self.retained.is_empty()
            || !self.bus.pending.read(nanocode_sync::Map::is_empty)
            || self
                .sessions
                .values()
                .any(|(_, c)| c.state.read(|s| !s.origins.is_empty()));
        self.activity.report(self.busy, busy);
        self.busy = busy;
    }

    fn disconnected(&mut self) {
        self.outgoing.wire.set(None);
        self.bus.hold();
        let bus = Arc::clone(&self.bus);
        let hold = self.options.callback_hold.unwrap_or(DEFAULT_CALLBACK_HOLD);
        let (handle, reg) = AbortHandle::new_pair();
        self.host.spawn(Box::pin(async move {
            if Abortable::new(nanocode_platform::sleep(hold), reg)
                .await
                .is_ok()
            {
                bus.fail_pending();
            }
        }));
        if let Some(prev) = self.hold.replace(handle) {
            prev.abort();
        }
        self.publish_work();
    }

    async fn reset(&mut self) {
        self.outgoing.wire.set(None);
        if let Some(t) = self.hold.take() {
            t.abort();
        }
        self.bus.fail_pending();
        self.outgoing.clear_backlog();
        for (_, task) in self.tasks.drain() {
            task.abort();
        }
        for (_, (session, _)) in std::mem::take(&mut self.sessions) {
            session.close().await;
        }
        while self.results.try_recv().is_ok() {}
        self.running.clear();
        self.calls.clear();
        self.turn_calls.clear();
        self.retained.clear();
        self.publish_work();
        self.publish_sessions();
        self.resumable = false;
        self.publish();
    }

    fn finish(&self, id: u64, live: ReplyResult) {
        let _ = self.finished.send(Done {
            id,
            live: LiveReply::Result(live),
            full: None,
            status: None,
        });
    }

    fn deliver(&mut self, done: Done) -> Result<(), CodeModeHostError> {
        let Done {
            id,
            live,
            full,
            status,
        } = done;
        self.tasks.remove(&id);
        let running = self.running.remove(&id);
        let reconnected = running
            .as_ref()
            .is_some_and(|r| r.connection != self.connection);
        let refused = matches!(&live, LiveReply::Result(Err(m)) if m == NOT_RECEIVED);
        let encode_live = |outgoing: &Outgoing, live: LiveReply| match live {
            LiveReply::Encoded(text) => Ok(text),
            LiveReply::Result(r) => reply_text(outgoing, id, r, status.as_deref()),
        };
        if let Some(running) = running {
            self.work_changed();
            if running.resumable && !refused {
                let (retained, shared) = match full {
                    Some(full) if !reconnected => (
                        RetainedText::Lazy(Some(full)),
                        Arc::new(encode_live(&self.outgoing, live)?),
                    ),
                    Some(full) => {
                        let (exec, st) = *full;
                        let shared = Arc::new(reply_text(
                            &self.outgoing,
                            id,
                            Ok(Some(SentCalls::new().encode(&exec))),
                            st.as_deref(),
                        )?);
                        (RetainedText::Ready(Arc::clone(&shared)), shared)
                    }
                    None => {
                        let shared = Arc::new(encode_live(&self.outgoing, live)?);
                        (RetainedText::Ready(Arc::clone(&shared)), shared)
                    }
                };
                let work = Arc::new(Pending {
                    kind: BusyKind::Reply,
                    since: Instant::now(),
                    ..Pending::clone(&running.work)
                });
                self.retained.insert(id, (retained, work));
                let _ = self.outgoing.push_shared(shared);
                return Ok(());
            }
        }
        let text = encode_live(&self.outgoing, live)?;
        let _ = self.outgoing.push(text);
        Ok(())
    }

    fn resume(&mut self, pending: &[u64]) -> Result<(), CodeModeHostError> {
        if let Some(t) = self.hold.take() {
            t.abort();
        }
        for text in self.bus.take_held() {
            self.outgoing.push(text)?;
        }
        self.outgoing.flush()?;
        let wanted: HashSet<_> = pending.iter().copied().collect();
        let before = self.retained.len();
        self.retained.retain(|id, _| wanted.contains(id));
        if self.retained.len() != before {
            self.work_changed();
        }
        for &id in pending {
            if let Some((retained, _)) = self.retained.get_mut(&id) {
                let text = retained.text(&self.outgoing, id)?;
                self.outgoing.push_shared(text)?;
            } else if !self.running.contains_key(&id) {
                self.outgoing.send(&Frame::Reply {
                    id,
                    result: Err(NOT_RECEIVED.into()),
                })?;
            }
        }
        Ok(())
    }

    fn spawn_simple(&mut self, id: u64, work: HostFuture<'static, ReplyResult>) {
        let finished = self.finished.clone();
        self.spawn(
            id,
            Box::pin(async move {
                let _ = finished.send(Done {
                    id,
                    live: LiveReply::Result(work.await),
                    full: None,
                    status: None,
                });
            }),
        );
    }

    async fn frame(&mut self, frame: Frame) -> Result<(), CodeModeHostError> {
        match frame {
            Frame::CallbackResult { id, result } => self.bus.answer(id, result),
            Frame::Ack { ids } => {
                let mut changed = false;
                for id in ids {
                    changed |= self.retained.remove(&id).is_some();
                }
                if changed {
                    self.work_changed();
                }
            }
            Frame::Resume { pending } => self.resume(&pending)?,
            Frame::Move => {
                if let Some(m) = self.moving.take() {
                    let _ = m.send(());
                }
            }
            Frame::Request {
                id,
                operation,
                max_frame_bytes,
                resumable,
                extend_yield,
            } => {
                self.request(id, operation, max_frame_bytes, resumable, extend_yield)
                    .await?;
            }
            _ => return Err(error("unexpected brain frame")),
        }
        Ok(())
    }

    async fn ensure_session(
        &mut self,
        id: u64,
        session_id: &str,
        selected_tools: Option<Vec<String>>,
    ) -> Result<(), String> {
        if selected_tools.is_some() && !self.host.selects_tools() {
            return Err(
                "hand tool selection is unavailable with dynamic hand providers; nothing was dispatched"
                    .into(),
            );
        }
        if let Some((session, catalog)) = self.sessions.get(session_id)
            && catalog.state.read(|s| s.selected_tools != selected_tools)
        {
            if catalog.state.read(|s| !s.origins.is_empty())
                || !session.running_tasks().is_empty()
                || self
                    .running
                    .iter()
                    .any(|(other, r)| *other != id && r.work.session_id == session_id)
            {
                return Err(
                    "hand tool selection cannot change while this session runs work; nothing was dispatched"
                        .into(),
                );
            }
            if let Some((session, _)) = self.sessions.remove(session_id) {
                self.publish_sessions();
                session.close().await;
            }
        }
        if self.sessions.contains_key(session_id) {
            return Ok(());
        }
        let catalog = CallbackCatalog {
            session_id: Arc::from(session_id),
            state: Arc::new(Atom::new(CallbackCatalogState {
                selected_tools: selected_tools.clone(),
                ..Default::default()
            })),
            bus: Arc::clone(&self.bus),
        };
        let brain = HandBrain {
            catalog: catalog.clone(),
            hands: Arc::clone(&self.callbacks),
        };
        let excluded = self
            .definitions()
            .await
            .into_iter()
            .filter(|d| {
                selected_tools
                    .as_ref()
                    .is_some_and(|names| !names.iter().any(|n| n == d.name()))
            })
            .map(|d| d.name().to_owned())
            .collect();
        let session = self
            .host
            .open(session_id, excluded, brain)
            .map_err(|e| e.to_string())?;
        self.sessions
            .insert(session_id.to_owned(), (session, catalog));
        self.publish_sessions();
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    async fn request(
        &mut self,
        id: u64,
        mut operation: Op,
        max_frame_bytes: Option<usize>,
        resumable: bool,
        extend_yield: bool,
    ) -> Result<(), CodeModeHostError> {
        let outgoing = self.outgoing.clone();
        if let Some(bytes) = max_frame_bytes {
            outgoing.limit.fetch_min(bytes, Ordering::Relaxed);
        }
        self.resumable |= resumable;
        let work = Arc::new(Pending::new(id, &operation));
        let known = self
            .running
            .get(&id)
            .map(|r| Arc::clone(&r.work))
            .or_else(|| self.retained.get(&id).map(|(_, w)| Arc::clone(w)));
        if let Some(known) = known {
            if known.id != work.id {
                outgoing.send(&Frame::Reply {
                    id,
                    result: Err(REQUEST_IN_USE.into()),
                })?;
            } else if let Some((retained, _)) = self.retained.get_mut(&id) {
                let text = retained.text(&outgoing, id)?;
                outgoing.push_shared(text)?;
            }
            return Ok(());
        }
        if self.activity.shared.draining.load(Ordering::Acquire)
            && matches!(&operation, Op::Execute { .. } | Op::Call { .. })
        {
            return outgoing.send(&Frame::Reply {
                id,
                result: Err(NOT_RECEIVED.into()),
            });
        }
        let session_id = work.session_id.clone();
        self.running.insert(
            id,
            Running {
                resumable,
                connection: self.connection,
                work: Arc::clone(&work),
                cancel: None,
            },
        );
        self.work_changed();
        self.publish();
        if let Op::Execute {
            local_tools,
            local_tools_key: Some(key),
            ..
        } = &mut operation
        {
            if !local_tools.is_empty() {
                self.brain_tools.insert(key.clone(), local_tools.clone());
            } else if let Some(known) = self.brain_tools.get(key) {
                local_tools.clone_from(known);
            } else if let Some(known) = self.earlier_brain_tools.remove(key) {
                local_tools.clone_from(&known);
                self.brain_tools.insert(key.clone(), known);
            } else {
                self.finish(id, Err(LOCAL_TOOLS_UNKNOWN.into()));
                return Ok(());
            }
        }
        match operation {
            Op::EndTurn {
                session_id,
                turn_id,
                hook_event_name,
            } => {
                self.turn_calls
                    .remove(&(session_id.clone(), turn_id.clone()));
                let host = Arc::clone(&self.host);
                self.spawn_simple(
                    id,
                    Box::pin(async move {
                        host.end_turn(&session_id, &turn_id, &hook_event_name).await;
                        Ok(None)
                    }),
                );
                return Ok(());
            }
            op @ (Op::Capabilities
            | Op::RequestCapability { .. }
            | Op::HostInfo
            | Op::Peer { .. }) => {
                let (host, device, host_info) = (
                    Arc::clone(&self.host),
                    self.options.device.clone(),
                    self.options.host_info.clone(),
                );
                self.spawn_simple(
                    id,
                    Box::pin(async move {
                        match op {
                            Op::RequestCapability { name, reason } => {
                                let offered = match &device {
                                    Some(d) => {
                                        d.capabilities().await.iter().any(|c| c.name == name)
                                    }
                                    None => false,
                                };
                                match (&device, offered) {
                                    (Some(d), true) => d.request(&name, &reason).await,
                                    _ => host.request_capability(&name, &reason).await,
                                }
                                .map(|p| Some(json!({ "permission": p })))
                            }
                            Op::HostInfo => match host_info {
                                Some(src) => Ok(Some(json!({ "host": src().await }))),
                                None => Err("this hand reports no host information".into()),
                            },
                            Op::Peer { operation } => host
                                .peer(operation)
                                .await
                                .map(Some)
                                .map_err(|e| e.to_string()),
                            _ => Ok(Some(
                                json!({ "capabilities": listed(&host, device.as_ref()).await }),
                            )),
                        }
                    }),
                );
                return Ok(());
            }
            op => operation = op,
        }
        if matches!(operation, Op::Execute { .. })
            && (self.options.tools_only || !self.host.runs_cells())
        {
            self.finish(
                id,
                Err("this hand runs no scripts; call its tools with hand from a script that runs elsewhere. Nothing ran.".into()),
            );
            return Ok(());
        }
        let selected = match &operation {
            Op::Execute { selected_tools, .. } | Op::Call { selected_tools, .. } => {
                Some(selected_tools.clone())
            }
            _ => None,
        };
        if let Some(selected_tools) = selected
            && let Err(msg) = self.ensure_session(id, &session_id, selected_tools).await
        {
            self.finish(id, Err(msg));
            return Ok(());
        }
        if matches!(
            &operation,
            Op::Cancel { .. } | Op::CancelTurn { turn_id: None, .. }
        ) {
            if let Some(c) = self.calls.remove(&session_id) {
                c.cancel();
            }
            self.turn_calls.retain(|(s, _), _| s != &session_id);
        }
        if let Op::CancelTurn {
            turn_id: Some(tid), ..
        } = &operation
        {
            if let Some(c) = self.turn_calls.remove(&(session_id.clone(), tid.clone())) {
                c.cancel();
            }
            self.finish(id, Ok(None));
            return Ok(());
        }
        if let Op::CancelCall { call_id, .. } = &operation {
            for r in self
                .running
                .values()
                .filter(|r| r.work.session_id == session_id && r.work.id == *call_id)
            {
                if let Some(c) = &r.cancel {
                    c.cancel();
                }
            }
            self.finish(id, Ok(None));
            return Ok(());
        }
        let session_calls = self.calls.entry(session_id.clone()).or_default().clone();
        let mut cancelled = match &operation {
            Op::Call {
                context:
                    RemoteContext {
                        turn_id: Some(tid), ..
                    },
                ..
            } => self
                .turn_calls
                .entry((session_id.clone(), tid.clone()))
                .or_insert_with(|| session_calls.child())
                .clone(),
            _ => session_calls,
        };
        if matches!(&operation, Op::Call { .. }) {
            cancelled = cancelled.child();
            if let Some(r) = self.running.get_mut(&id) {
                r.cancel = Some(cancelled.clone());
            }
        }
        if let Op::Execute {
            hand,
            local_tools,
            context,
            ..
        } = &operation
        {
            if let Some(hand) = hand {
                self.callbacks.name.set(Some(hand.clone()));
            }
            if let Some((_, catalog)) = self.sessions.get(&session_id)
                && let Err(issue) =
                    catalog.register(&context.call_id, &work.label, local_tools.clone())
            {
                self.finish(id, Err(issue.to_string()));
                return Ok(());
            }
        }
        let session = if matches!(&operation, Op::Cancel { .. }) {
            let removed = self.sessions.remove(&session_id);
            self.publish_sessions();
            removed
        } else {
            self.sessions
                .get(&session_id)
                .map(|(s, c)| (Arc::clone(s), c.clone()))
        }
        .map(|(s, c)| {
            let turn = c.state.read(|st| st.turn);
            (s, c, turn)
        });
        if let Some((session, catalog, turn)) = &session {
            match &operation {
                Op::CancelTurn { .. } => {
                    session
                        .cancel_turn(&mut Observer {
                            id,
                            outgoing: outgoing.clone(),
                            catalog: catalog.clone(),
                            calls: SentCalls::new(),
                            extend_yield: false,
                        })
                        .await;
                    catalog.finish_turn(Some(*turn));
                    self.finish(id, Ok(None));
                    return Ok(());
                }
                Op::BeginTurn { .. } => {
                    session.begin_turn();
                    catalog.state.update(|s| s.turn += 1);
                    self.finish(id, Ok(None));
                    return Ok(());
                }
                Op::SettlePreempt { .. } => {
                    session.settle_preempt();
                    self.finish(id, Ok(None));
                    return Ok(());
                }
                Op::DetachTurn { session_id } => {
                    session
                        .detach_turn(&mut |origin| {
                            Box::new(DetachedObserver {
                                session_id: session_id.clone(),
                                origin_call_id: origin.into(),
                                outgoing: outgoing.clone(),
                                catalog: catalog.clone(),
                                calls: SentCalls::new(),
                            })
                        })
                        .await;
                    self.finish(id, Ok(None));
                    return Ok(());
                }
                _ => {}
            }
        }
        let finished = self.finished.clone();
        self.spawn(
            id,
            Box::pin(async move {
                let (mut status, mut full) = (None, None);
                let live = run(
                    id,
                    operation,
                    session,
                    &outgoing,
                    resumable,
                    extend_yield,
                    &cancelled,
                    &mut status,
                    &mut full,
                )
                .await
                .unwrap_or_else(|e| LiveReply::Result(Err(e.to_string())));
                let _ = finished.send(Done {
                    id,
                    live,
                    full,
                    status,
                });
            }),
        );
        Ok(())
    }
}

fn encode_execution(
    execution: CodeModeExecution,
    observer: &mut Observer,
    outgoing: &Outgoing,
    resumable: bool,
    status: &mut Option<String>,
    full: &mut Option<FullReply>,
) -> LiveReply {
    let line = status_line(&execution);
    *status = Some(line.clone());
    observer.calls.rebase(outgoing.epoch.load(Ordering::SeqCst));
    let live = observer.calls.encode(&execution);
    if resumable {
        *full = Some(Box::new((execution, Some(line))));
    }
    LiveReply::Result(Ok(Some(live)))
}

#[allow(clippy::too_many_arguments)]
async fn run(
    id: u64,
    operation: Op,
    session: Option<(Arc<dyn HandSession>, CallbackCatalog, u64)>,
    outgoing: &Outgoing,
    resumable: bool,
    extend_yield: bool,
    cancelled: &Cancel,
    status: &mut Option<String>,
    full: &mut Option<FullReply>,
) -> Result<LiveReply, CodeModeHostError> {
    let Some((session, catalog, turn)) = session else {
        return match operation {
            Op::Wait { input, .. } => {
                let started = Instant::now();
                match crate::code_mode_spec::wait_arguments(&input) {
                    Ok(_) => Err(error(NO_CELLS)),
                    Err(msg) => {
                        let exec = CodeModeExecution::failed(
                            started.elapsed().as_secs_f64(),
                            &msg,
                            Vec::new(),
                        );
                        *status = Some(status_line(&exec));
                        Ok(LiveReply::Result(Ok(Some(
                            SentCalls::new().execution(exec),
                        ))))
                    }
                }
            }
            Op::Execute { .. } | Op::Call { .. } => Err(error(NO_CELLS)),
            Op::Notices { .. } => Ok(LiveReply::Result(Ok(Some(json!(JobNotices::default()))))),
            _ => Ok(LiveReply::Result(Ok(None))),
        };
    };
    let answered = Some(Arc::clone(&catalog.bus.answers));
    let mut observer = Observer {
        id,
        outgoing: outgoing.clone(),
        catalog: catalog.clone(),
        calls: SentCalls::new().answers(answered.clone()).asks(answered),
        extend_yield,
    };
    match operation {
        Op::Execute {
            source, context, ..
        } => {
            let mut guard = OriginGuard(catalog.clone(), context.call_id.clone(), false);
            let result = session
                .execute(&source, context.owned(), &mut observer)
                .await;
            if !result
                .as_ref()
                .is_ok_and(|e| e.cell.as_ref().is_some_and(|c| c.running))
            {
                catalog.forget(&guard.1);
            }
            guard.2 = true;
            Ok(encode_execution(
                result?,
                &mut observer,
                outgoing,
                resumable,
                status,
                full,
            ))
        }
        Op::Wait { input, context } => {
            let exec = session.wait(&input, context.owned(), &mut observer).await?;
            if let Some(cell) = &exec.cell {
                if cell.running {
                    catalog.state.update(|s| {
                        if let Some(e) = s.origins.iter_mut().find(|e| e.id == cell.origin_call_id)
                        {
                            e.turn = turn;
                        }
                    });
                } else {
                    catalog.forget(&cell.origin_call_id);
                }
            }
            Ok(encode_execution(
                exec,
                &mut observer,
                outgoing,
                resumable,
                status,
                full,
            ))
        }
        Op::Call {
            name,
            input,
            context,
            ..
        } => nanocode_sync::select! {
            output = session.call(&name, input, context.owned()) => {
                match encode_call_reply_fast(id, output, outgoing.limit.load(Ordering::Relaxed))? {
                    FastCallEncode::Direct(text) => Ok(LiveReply::Encoded(text)),
                    FastCallEncode::Fallback(out) => {
                        encode_output(*out).map(|v| LiveReply::Result(Ok(Some(v))))
                    }
                }
            }
            () = cancelled.cancelled() => Err(error(CALL_CANCELLED)),
        },
        Op::Notices {
            session_id,
            yield_time_ms,
        } => Ok(LiveReply::Result(Ok(Some(json!(
            session
                .notices(&session_id, Duration::from_millis(yield_time_ms))
                .await
        ))))),
        Op::Cancel { .. } => {
            session.cancel(&mut observer).await;
            catalog.finish_turn(None);
            session.close().await;
            Ok(LiveReply::Result(Ok(None)))
        }
        Op::Preempt { .. } => {
            session.preempt().await;
            Ok(LiveReply::Result(Ok(None)))
        }
        _ => Ok(LiveReply::Result(Ok(None))),
    }
}

impl Drop for State {
    fn drop(&mut self) {
        self.activity.report(self.busy, false);
        self.activity
            .shared
            .boards
            .update(|b| b.retain(|other| !Arc::ptr_eq(other, &self.board)));
    }
}
