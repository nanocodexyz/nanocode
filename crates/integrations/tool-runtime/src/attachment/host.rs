use super::{
    AttachmentCallOutcome, AttachmentError, AttachmentTarget, TextFrames, build_ws_request,
    catalog_err, catalog_wait_error, dial_upgrade_error, driver, extract_bearer_auth, now_ms,
    protocol::JSON_SAFE_INTEGER_MAX, reconnect_delay, transport_err, valid_safe_identifier,
};
use crate::{
    Tool, ToolContext, ToolDefinition, ToolInput, ToolOutput, ToolResult,
    contract::{ToolError, ToolOutputWire},
};
use nanocode_executor::{TcpListener, TcpStream, ToSocketAddrs};
use nanocode_http::types::StatusCode;
use nanocode_sync::{
    Atom, Sink, SinkExt, Slot, Stream, StreamExt, future::BoxFuture, mpsc, oneshot, watch,
};
use nanocode_websocket::{
    CloseCode, CloseFrame,
    server::{ErrorResponse, Request, Response},
};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use std::{
    collections::HashMap,
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
const RECOVER_BATCH_LIMIT: usize = 100;
const PUBLIC_TOOL_NAME_LIMIT: usize = 128;
const PROTOCOL_IDENTIFIER_LIMIT: usize = 128;
const TURN_ID_LIMIT: usize = 256;
const WEBSOCKET_CLOSE_REASON_LIMIT: usize = 123;
const NAMESPACE_SEPARATOR: &str = "__";
const T: &str = "nanocode_code_mode::attachment";
#[derive(Clone)]
pub struct RemoteRunner {
    inner: Arc<Inner>,
}
struct Inner {
    namespace: Box<str>,
    catalog: watch::Sender<Option<Arc<[Arc<RemoteSpec>]>>>,
    failure: watch::Sender<Option<AttachmentError>>,
    connected: watch::Sender<bool>,
    state: Atom<State>,
}
#[derive(Clone, Default)]
struct State {
    revoked: bool,
    generation: u64,
    connection: Option<Connection>,
    runtime_id: Option<Box<str>>,
    catalog: Option<Arc<Value>>,
    pending: HashMap<Box<str>, Pending>,
    last_turn_ended: Option<[Box<str>; 3]>,
    deferred_frames: Vec<String>,
    call_timeout_ms: Option<u64>,
    workspace: Option<PathBuf>,
}
#[derive(Clone)]
struct Connection {
    generation: u64,
    outbound: mpsc::UnboundedSender<Outbound>,
}
type Reply = oneshot::Sender<(Value, Option<Box<str>>)>;
#[derive(Clone)]
struct Pending {
    frame: Arc<str>,
    sent: bool,
    result: Arc<Slot<Reply>>,
}
impl Pending {
    fn resolve(&self, outcome: Value, runtime_id: Option<Box<str>>) {
        if let Some(tx) = self.result.take() {
            let _ = tx.send((outcome, runtime_id));
        }
    }
}
enum Outbound {
    Call(Box<str>),
    Frame(String),
}
struct RemoteSpec {
    remote_name: Box<str>,
    definition: ToolDefinition,
    parallel_safe: bool,
    timeout_ms: u64,
    routing: Option<nanocode_tool_host::WorkspaceToolRouting>,
}
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum RunnerFrame {
    Catalog {
        runtime_id: String,
        tools: Value,
        #[serde(default)]
        machines: Vec<RunnerMachine>,
    },
    Diagnostic {},
    Result {
        call_id: String,
        outcome: Value,
    },
    Status {
        call_id: String,
        state: String,
    },
    Drain {},
}
#[derive(Deserialize)]
struct RunnerMachine {
    workspace: PathBuf,
}
#[derive(Deserialize)]
struct CatalogEntry {
    definition: ToolDefinition,
    parallel_safe: bool,
    timeout_ms: u64,
    #[serde(default)]
    routing: Option<Box<str>>,
}
#[derive(Deserialize)]
struct Outcome {
    status: OutcomeStatus,
    #[serde(default)]
    output: Option<Box<RawValue>>,
    #[serde(default)]
    message: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum OutcomeStatus {
    Completed,
    Unavailable,
    Ambiguous,
}
impl fmt::Debug for RemoteRunner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteRunner")
            .field("namespace", &self.inner.namespace)
            .field("connected", &self.is_connected())
            .finish_non_exhaustive()
    }
}
impl RemoteRunner {
    pub fn new(namespace: impl Into<String>) -> Result<Self, AttachmentError> {
        let ns = namespace.into();
        let valid = ns.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && ns
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            && !ns.contains(NAMESPACE_SEPARATOR)
            && !ns.ends_with('_');
        if !valid {
            return Err(catalog_err(format!(
                "runner namespace `{ns}` must start with an ASCII letter, contain only ASCII alphanumerics, `_`, or `-`, and must not contain `__` or end with `_`"
            )));
        }
        Ok(Self {
            inner: Arc::new(Inner {
                namespace: ns.into(),
                catalog: watch::channel(None).0,
                failure: watch::channel(None).0,
                connected: watch::channel(false).0,
                state: Atom::default(),
            }),
        })
    }
    pub fn with_call_timeout(self, timeout: Duration) -> Result<Self, AttachmentError> {
        let ms = u64::try_from(timeout.as_millis()).map_err(transport_err)?;
        if ms == 0 || ms > JSON_SAFE_INTEGER_MAX || Duration::from_millis(ms) != timeout {
            return Err(transport_err(
                "call timeout must be positive whole milliseconds within the protocol integer range",
            ));
        }
        self.inner.state.update(|s| s.call_timeout_ms = Some(ms));
        Ok(self)
    }
    #[must_use]
    pub fn namespace(&self) -> &str {
        &self.inner.namespace
    }
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.inner.state.read(|s| s.connection.is_some())
    }
    pub(crate) fn runtime_id(&self) -> Option<Box<str>> {
        self.inner.state.read(|s| s.runtime_id.clone())
    }
    pub(crate) fn connection_status(&self) -> watch::Receiver<bool> {
        self.inner.connected.subscribe()
    }
    pub(crate) fn failure_status(&self) -> watch::Receiver<Option<AttachmentError>> {
        self.inner.failure.subscribe()
    }
    pub(crate) fn revoke(&self) {
        let pending = self.inner.state.update(|s| {
            s.revoked = true;
            std::mem::take(&mut s.pending)
        });
        for (_, p) in pending {
            let (status, message) = if p.sent {
                (
                    "ambiguous",
                    "runner was disconnected before returning a receipt",
                )
            } else {
                (
                    "unavailable",
                    "runner was disconnected before the call was dispatched",
                )
            };
            p.resolve(json!({"status": status, "message": message}), None);
        }
    }
    fn build_tools(&self, specs: &[Arc<RemoteSpec>]) -> RemoteTools {
        RemoteTools {
            namespace: self.inner.namespace.clone(),
            workspace: self.inner.state.read(|s| s.workspace.clone()),
            tools: specs
                .iter()
                .map(|spec| RemoteTool {
                    runner: Arc::clone(&self.inner),
                    spec: Arc::clone(spec),
                })
                .collect(),
        }
    }
    pub(crate) fn tools_snapshot(&self) -> Option<RemoteTools> {
        Some(self.build_tools(&self.inner.catalog.borrow().clone()?))
    }
    pub fn tools<'call>(&'call self) -> BoxFuture<'call, Result<RemoteTools, AttachmentError>> {
        Box::pin(async move {
            let mut catalog = self.inner.catalog.subscribe();
            let mut failure = self.inner.failure.subscribe();
            let timeout_ms = self.inner.state.read(|s| s.call_timeout_ms);
            let wait = async {
                nanocode_sync::select! {
                    res = catalog.wait_for(Option::is_some) => res.map_err(|_| AttachmentError::Closed)?.clone().ok_or(AttachmentError::Closed),
                    res = failure.wait_for(Option::is_some) => Err(res.map_err(|_| AttachmentError::Closed)?.clone().unwrap_or(AttachmentError::Closed)),
                }
            };
            let specs = match timeout_ms {
                Some(ms) => nanocode_platform::timeout(Duration::from_millis(ms), wait).await.map_err(|_| {
                    transport_err(format!(
                        "runner `{}` unavailable: no catalog before the configured connection deadline",
                        self.namespace()
                    ))
                })??,
                None => wait.await?,
            };
            Ok(self.build_tools(&specs))
        })
    }
    pub async fn serve<T, E>(&self, mut transport: T) -> Result<(), AttachmentError>
    where
        T: Stream<Item = Result<String, E>> + Sink<String, Error = E> + Unpin,
        E: fmt::Display,
    {
        let first = match nanocode_platform::timeout(driver::HANDSHAKE_TIMEOUT, transport.next())
            .await
            .map_err(catalog_wait_error)?
        {
            Some(Ok(text)) => text,
            Some(Err(e)) => return Err(catalog_wait_error(e)),
            None => return Err(transport_err("runner closed before publishing its catalog")),
        };
        self.serve_catalog(first, transport).await
    }
    pub(crate) async fn serve_catalog<T, E>(
        &self,
        first: String,
        mut transport: T,
    ) -> Result<(), AttachmentError>
    where
        T: Stream<Item = Result<String, E>> + Sink<String, Error = E> + Unpin,
        E: fmt::Display,
    {
        let RunnerFrame::Catalog {
            runtime_id,
            tools,
            machines,
        } = parse_frame(&first)?
        else {
            return Err(AttachmentError::Fenced(
                "runner must publish its catalog first".into(),
            ));
        };
        if !valid_safe_identifier(&runtime_id, PROTOCOL_IDENTIFIER_LIMIT) {
            return Err(catalog_err("invalid runner runtime identity"));
        }
        let workspace = match machines.as_slice() {
            [] => None,
            [m] if m.workspace.is_absolute() => Some(m.workspace.clone()),
            _ => {
                return Err(catalog_err(
                    "runner must advertise one absolute workspace for automatic routing",
                ));
            }
        };
        let (generation, mut outbound, backlog) =
            self.inner.attach(&runtime_id, tools, workspace)?;
        let _lease = ConnectionLease {
            inner: Arc::clone(&self.inner),
            generation,
        };
        let res = self
            .connection(&mut transport, generation, &mut outbound, backlog)
            .await;
        self.inner.detach(generation);
        res
    }
    async fn connection<T, E>(
        &self,
        transport: &mut T,
        generation: u64,
        outbound: &mut mpsc::UnboundedReceiver<Outbound>,
        backlog: Vec<String>,
    ) -> Result<(), AttachmentError>
    where
        T: Stream<Item = Result<String, E>> + Sink<String, Error = E> + Unpin,
        E: fmt::Display,
    {
        send_text(transport, json!({"type": "ready"}).to_string()).await?;
        for frame in backlog {
            send_text(transport, frame).await?;
        }
        let mut draining = false;
        loop {
            nanocode_sync::select! {
                cmd = outbound.recv(), if !draining => {
                    let Some(cmd) = cmd else { return Ok(()) };
                    let frame = match cmd {
                        Outbound::Call(id) => match self.inner.take_frame(generation, &id, true) {
                            Some(f) => f,
                            None => continue,
                        },
                        Outbound::Frame(f) => f,
                    };
                    send_text(transport, frame).await?;
                }
                incoming = transport.next() => {
                    let text = match incoming {
                        Some(Ok(t)) => t,
                        Some(Err(e)) => return Err(transport_err(e)),
                        None => return Ok(()),
                    };
                    match parse_frame(&text)? {
                        RunnerFrame::Result { call_id, outcome } => {
                            self.inner.deliver(generation, &call_id, outcome);
                            send_text(transport, json!({"type": "ack", "call_id": call_id}).to_string()).await?;
                        }
                        RunnerFrame::Status { call_id, state } => match state.as_str() {
                            "running" => {}
                            "missing" => if let Some(f) = self.inner.take_frame(generation, &call_id, false) {
                                send_text(transport, f).await?;
                            },
                            state => return Err(AttachmentError::Fenced(format!("runner reported unknown call state `{state}`").into())),
                        },
                        RunnerFrame::Diagnostic {} => {}
                        RunnerFrame::Drain {} => {
                            if draining {
                                return Err(AttachmentError::Fenced("runner drained twice".into()));
                            }
                            draining = true;
                            self.inner.detach(generation);
                            while let Ok(cmd) = outbound.try_recv() {
                                if let Outbound::Frame(f) = cmd {
                                    send_text(transport, f).await?;
                                }
                            }
                            send_text(transport, json!({"type": "draining"}).to_string()).await?;
                        }
                        RunnerFrame::Catalog { .. } => {
                            return Err(AttachmentError::Fenced("runner published a catalog after it was ready".into()));
                        }
                    }
                }
            }
        }
    }
    pub fn connect(&self, target: AttachmentTarget) -> Result<RunnerConnection, AttachmentError> {
        self.connect_established(target, None)
    }
    pub(crate) fn connect_established(
        &self,
        target: AttachmentTarget,
        mut initial: Option<(DialedSocket, String)>,
    ) -> Result<RunnerConnection, AttachmentError> {
        let req = build_ws_request(target.endpoint().as_str(), target.bearer(), false)?;
        let runner = self.clone();
        Ok(RunnerConnection(nanocode_platform::spawn_task(
            async move {
                let mut backoff = driver::INITIAL_TRANSPORT_BACKOFF;
                loop {
                    let connected = match initial.take() {
                        Some((socket, first)) => Ok((socket, Some(first))),
                        None => nanocode_platform::timeout(driver::HANDSHAKE_TIMEOUT, async {
                            let connector = driver::tls_connector(&req).await?;
                            nanocode_websocket::connect_async_tls_with_config(
                                req.clone(),
                                None,
                                false,
                                connector,
                            )
                            .await
                        })
                        .await
                        .map_err(|e| {
                            nanocode_websocket::Error::Io(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                e,
                            ))
                        })
                        .and_then(|r| r)
                        .map(|(s, _)| (s, None)),
                    };
                    let failure = match connected {
                        Ok((socket, first)) => {
                            let mut frames = TextFrames(socket);
                            let served = match first {
                                Some(first) => runner.serve_catalog(first, &mut frames).await,
                                None => {
                                    nanocode_trace::debug!(target: T, runner = runner.namespace(), "waiting for runner catalog after WebSocket upgrade");
                                    runner.serve(&mut frames).await
                                }
                            };
                            if let Err(
                                e @ (AttachmentError::Catalog(_) | AttachmentError::Fenced(_)),
                            ) = served
                            {
                                runner.inner.failure.send_replace(Some(e));
                                return;
                            }
                            served.err()
                        }
                        Err(cause) => {
                            let failure = dial_upgrade_error(cause);
                            if matches!(failure, AttachmentError::Authentication(_)) {
                                runner.inner.failure.send_replace(Some(failure));
                                return;
                            }
                            Some(failure)
                        }
                    };
                    let delay = reconnect_delay(&mut backoff);
                    let delay_ms = delay.as_millis();
                    if let Some(error) = failure {
                        nanocode_trace::warn!(target: T, runner = runner.namespace(), %error, reconnect_delay_ms = delay_ms, "runner connection failed");
                    } else {
                        nanocode_trace::debug!(target: T, runner = runner.namespace(), reconnect_delay_ms = delay_ms, "runner connection closed");
                    }
                    nanocode_platform::sleep(delay).await;
                }
            },
        )))
    }
}
impl Inner {
    fn attach(
        &self,
        runtime_id: &str,
        tools: Value,
        workspace: Option<PathBuf>,
    ) -> Result<(u64, mpsc::UnboundedReceiver<Outbound>, Vec<String>), AttachmentError> {
        let specs = parse_catalog(&self.namespace, &tools)?;
        let tools = Arc::new(tools);
        let (generation, rx, backlog, first, lost) = self.state.modify(|s| {
            if s.revoked {
                return Err(AttachmentError::Closed);
            }
            if s.connection.is_some() {
                return Err(catalog_err("runner already has a live connection"));
            }
            if s.catalog.is_some() && s.workspace != workspace {
                return Err(catalog_err(
                    "runner workspace differs from its pinned catalog",
                ));
            }
            if s.catalog.as_ref().is_some_and(|p| **p != *tools) {
                return Err(catalog_err(format!(
                    "runner `{}` published a catalog that differs from the pinned catalog",
                    self.namespace
                )));
            }
            let mut lost = Vec::new();
            if s.runtime_id
                .as_deref()
                .is_some_and(|prev| prev != runtime_id)
            {
                let ids: Vec<_> = s
                    .pending
                    .iter()
                    .filter(|(_, p)| p.sent)
                    .map(|(k, _)| k.clone())
                    .collect();
                lost.extend(ids.into_iter().filter_map(|k| s.pending.remove(&k)));
            }
            s.runtime_id = Some(runtime_id.into());
            s.generation += 1;
            let generation = s.generation;
            let (outbound, rx) = mpsc::unbounded_channel();
            s.connection = Some(Connection {
                generation,
                outbound,
            });
            let mut backlog = std::mem::take(&mut s.deferred_frames);
            let mut recover = Vec::new();
            for (id, p) in &mut s.pending {
                if p.sent {
                    recover.push(id.clone());
                } else {
                    p.sent = true;
                    backlog.push(p.frame.to_string());
                }
            }
            for batch in recover.chunks(RECOVER_BATCH_LIMIT) {
                backlog.push(json!({"type": "recover", "call_ids": batch}).to_string());
            }
            let first = s.catalog.is_none();
            if first {
                s.catalog = Some(Arc::clone(&tools));
                s.workspace.clone_from(&workspace);
            }
            Ok((generation, rx, backlog, first, lost))
        })?;
        for p in lost {
            p.resolve(
                json!({"status": "ambiguous", "message": "runner restarted before returning a receipt"}),
                None,
            );
        }
        if first {
            self.catalog.send_replace(Some(specs));
        }
        self.failure.send_replace(None);
        self.publish_connection();
        Ok((generation, rx, backlog))
    }
    fn detach(&self, generation: u64) {
        if self
            .state
            .try_update(|s| {
                s.connection
                    .as_ref()
                    .is_some_and(|c| c.generation == generation)
                    .then(|| s.connection = None)
            })
            .is_some()
        {
            self.publish_connection();
        }
    }
    fn publish_connection(&self) {
        self.connected.send_if_modified(|v| {
            let cur = self.state.read(|s| s.connection.is_some());
            std::mem::replace(v, cur) != cur
        });
    }
    fn take_frame(&self, generation: u64, call_id: &str, only_unsent: bool) -> Option<String> {
        self.state.try_update(|s| {
            s.connection
                .as_ref()
                .filter(|c| c.generation == generation)?;
            let p = s
                .pending
                .get_mut(call_id)
                .filter(|p| !only_unsent || !p.sent)?;
            p.sent = true;
            Some(p.frame.to_string())
        })
    }
    fn deliver(&self, generation: u64, call_id: &str, outcome: Value) {
        if let Some((p, rt)) = self.state.try_update(|s| {
            (s.generation == generation)
                .then(|| s.pending.remove(call_id).map(|p| (p, s.runtime_id.clone())))
                .flatten()
        }) {
            p.resolve(outcome, rt);
        }
    }
    fn send_or_defer(&self, frame: String, change: impl Fn(&mut State) -> bool) {
        let tx = self.state.try_update(|s| {
            change(s).then(|| match &s.connection {
                Some(c) => Some(c.outbound.clone()),
                None => {
                    s.deferred_frames.push(frame.clone());
                    None
                }
            })
        });
        if let Some(Some(tx)) = tx {
            let _ = tx.send(Outbound::Frame(frame));
        }
    }
    fn cancel(&self, call_id: &str) {
        let frame = json!({"type": "cancel", "call_id": call_id}).to_string();
        self.send_or_defer(frame, |s| s.pending.remove(call_id).is_some_and(|p| p.sent));
    }
    async fn call(
        self: &Arc<Self>,
        spec: &RemoteSpec,
        input: Value,
        context: ToolContext<'_>,
    ) -> Result<(Value, Option<Box<str>>), AttachmentError> {
        let session_id = context.session_id();
        if !valid_safe_identifier(session_id, PROTOCOL_IDENTIFIER_LIMIT) {
            return Err(transport_err(format!(
                "session id `{session_id}` is not a valid attachment identifier"
            )));
        }
        if context
            .turn_id()
            .is_some_and(|t| t.is_empty() || t.len() > TURN_ID_LIMIT)
        {
            return Err(transport_err(
                "turn id is not a valid attachment turn identifier",
            ));
        }
        let token_budget =
            if context.output_token_budget() == crate::contract::DEFAULT_TOOL_OUTPUT_TOKENS {
                JSON_SAFE_INTEGER_MAX
            } else {
                let b = u64::try_from(context.output_token_budget()).map_err(transport_err)?;
                if b > JSON_SAFE_INTEGER_MAX {
                    return Err(transport_err(
                        "output token budget exceeds the protocol integer range",
                    ));
                }
                b
            };
        let call_id: Box<str> = nanocode_platform::uuid_v4().to_string().into();
        let now = now_ms();
        let timeout_ms = self
            .state
            .read(|s| s.call_timeout_ms)
            .map_or(spec.timeout_ms, |p| p.min(spec.timeout_ms));
        let deadline_at = if timeout_ms == JSON_SAFE_INTEGER_MAX {
            JSON_SAFE_INTEGER_MAX
        } else {
            now.checked_add(timeout_ms)
                .filter(|v| *v <= JSON_SAFE_INTEGER_MAX)
                .ok_or_else(|| transport_err("call deadline exceeds the protocol integer range"))?
        };
        let mut frame = json!({
            "type": "call", "session_id": session_id, "call_id": call_id, "model": context.model(),
            "name": spec.remote_name, "input": input, "output_token_budget": token_budget,
            "output_byte_budget": JSON_SAFE_INTEGER_MAX, "deadline_at": deadline_at,
        });
        if let Some(t) = context.turn_id() {
            frame["turn_id"] = t.into();
        }
        let (tx, rx) = oneshot::channel();
        let pending = Pending {
            frame: frame.to_string().into(),
            sent: false,
            result: Arc::new(Slot::new(Some(tx))),
        };
        let outbound = self.state.modify(|s| {
            if s.revoked {
                return Err(AttachmentError::Closed);
            }
            s.pending.insert(call_id.clone(), pending.clone());
            Ok(s.connection.as_ref().map(|c| c.outbound.clone()))
        })?;
        if let Some(tx) = outbound {
            let _ = tx.send(Outbound::Call(call_id.clone()));
        }
        let guard = CancelOnDrop {
            inner: Arc::clone(self),
            call_id,
        };
        let waited =
            nanocode_platform::timeout(Duration::from_millis(deadline_at.saturating_sub(now)), rx)
                .await;
        let dispatched = self
            .state
            .read(|s| s.pending.get(&guard.call_id).is_some_and(|p| p.sent));
        let call_id = guard.call_id.clone();
        drop(guard);
        let timeout_err = |ambiguous| AttachmentError::Timeout {
            runner: self.namespace.clone(),
            call_id,
            outcome: if ambiguous {
                AttachmentCallOutcome::Ambiguous
            } else {
                AttachmentCallOutcome::Unavailable
            },
        };
        match waited {
            Ok(Ok(outcome)) => {
                if matches!(
                    outcome.0.get("message").and_then(Value::as_str),
                    Some("tool deadline elapsed" | "tool deadline elapsed before execution")
                ) {
                    return Err(timeout_err(
                        outcome.0.get("status").and_then(Value::as_str) == Some("ambiguous"),
                    ));
                }
                Ok(outcome)
            }
            Ok(Err(_)) => Err(AttachmentError::Closed),
            Err(_) => Err(timeout_err(dispatched)),
        }
    }
    fn turn_ended(
        &self,
        session_id: &str,
        turn_id: &str,
        hook: &str,
    ) -> Result<(), AttachmentError> {
        if !valid_safe_identifier(session_id, PROTOCOL_IDENTIFIER_LIMIT)
            || turn_id.is_empty()
            || turn_id.len() > TURN_ID_LIMIT
            || !matches!(hook, "Stop" | "Interrupt" | "SubagentStop")
        {
            return Err(transport_err(
                "turn end is not expressible in the attachment protocol",
            ));
        }
        let key: [Box<str>; 3] = [session_id.into(), turn_id.into(), hook.into()];
        let frame = json!({"type": "turn_ended", "session_id": session_id, "turn_id": turn_id, "hook_event_name": hook}).to_string();
        self.send_or_defer(frame, |s| {
            let changed = s.last_turn_ended.as_ref() != Some(&key);
            if changed {
                s.last_turn_ended = Some(key.clone());
            }
            changed
        });
        Ok(())
    }
}
struct CancelOnDrop {
    inner: Arc<Inner>,
    call_id: Box<str>,
}
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.inner.cancel(&self.call_id);
    }
}
#[derive(Clone)]
pub struct RemoteTools {
    namespace: Box<str>,
    tools: Vec<RemoteTool>,
    workspace: Option<PathBuf>,
}
impl fmt::Debug for RemoteTools {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.tools.iter().map(RemoteTool::name))
            .finish()
    }
}
impl RemoteTools {
    pub fn namespace(&self) -> &str {
        &self.namespace
    }
    #[must_use]
    pub fn workspace(&self) -> Option<&Path> {
        self.workspace.as_deref()
    }
    pub fn iter(&self) -> impl Iterator<Item = &RemoteTool> {
        self.tools.iter()
    }
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&RemoteTool> {
        self.tools.iter().find(|t| t.name() == name)
    }
}
impl IntoIterator for RemoteTools {
    type Item = RemoteTool;
    type IntoIter = std::vec::IntoIter<RemoteTool>;
    fn into_iter(self) -> Self::IntoIter {
        self.tools.into_iter()
    }
}
#[derive(Clone)]
pub struct RemoteTool {
    runner: Arc<Inner>,
    spec: Arc<RemoteSpec>,
}
impl fmt::Debug for RemoteTool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteTool")
            .field("name", &self.name())
            .field("remote_name", &self.remote_name())
            .finish()
    }
}
impl RemoteTool {
    pub(crate) fn runtime_id(&self) -> Option<Box<str>> {
        self.runner.state.read(|s| s.runtime_id.clone())
    }
    pub(crate) fn native_definition(&self) -> ToolDefinition {
        let mut def = self.spec.definition.clone();
        if let ToolDefinition::Function { name, .. } | ToolDefinition::Custom { name, .. } =
            &mut def
        {
            *name = self.spec.remote_name.clone();
        }
        def
    }
    #[must_use]
    pub fn name(&self) -> &str {
        self.spec.definition.name()
    }
    #[must_use]
    pub fn remote_name(&self) -> &str {
        &self.spec.remote_name
    }
    pub(crate) fn routing(&self) -> Option<nanocode_tool_host::WorkspaceToolRouting> {
        self.spec.routing
    }
    #[must_use]
    pub fn namespace(&self) -> &str {
        &self.runner.namespace
    }
    pub(crate) async fn execute_with_runtime(
        &self,
        input: ToolInput,
        context: ToolContext<'_>,
    ) -> Result<(ToolOutput, Option<Box<str>>), ToolError> {
        let input = match input {
            ToolInput::Function(_) | ToolInput::SharedFunction(_) => {
                let v: Value = serde_json::from_str(input.function_str()?)?;
                if !v.is_object() {
                    return Err(format!("`{}` requires an object input", self.name()).into());
                }
                v
            }
            ToolInput::Freeform(s) => Value::String(s),
        };
        let (outcome, runtime_id) = self.runner.call(&self.spec, input, context).await?;
        let Outcome {
            status,
            output,
            message,
        } = serde_json::from_str(&outcome.to_string())?;
        let (ns, rname) = (&self.runner.namespace, self.remote_name());
        match (status, output) {
            (OutcomeStatus::Completed, Some(out)) => {
                Ok(ToolOutput::from_wire(serde_json::from_str::<
                    ToolOutputWire,
                >(out.get())?)?)
            }
            (OutcomeStatus::Completed, None) => {
                Err(format!("runner `{ns}` completed `{rname}` without an output").into())
            }
            (OutcomeStatus::Unavailable, _) => {
                Err(format!("runner `{ns}` could not run `{rname}`: {message}").into())
            }
            (OutcomeStatus::Ambiguous, _) => Err(format!(
                "runner `{ns}` call to `{rname}` has an unknown outcome: {message}"
            )
            .into()),
        }
        .map(|out| (out, runtime_id))
    }
}
impl Tool for RemoteTool {
    fn definition(&self) -> ToolDefinition {
        self.spec.definition.clone()
    }
    fn supports_parallel_tool_calls(&self) -> bool {
        self.spec.parallel_safe
    }
    fn end_turn<'a, 'b, 'c, 'd, 'r>(
        &'a self,
        s: &'b str,
        t: &'c str,
        h: &'d str,
    ) -> BoxFuture<'r, Result<(), ToolError>>
    where
        'a: 'r,
        'b: 'r,
        'c: 'r,
        'd: 'r,
        Self: 'r,
    {
        Box::pin(async move { Ok(self.runner.turn_ended(s, t, h)?) })
    }
    fn execute<'a, 'b, 'r>(
        &'a self,
        input: ToolInput,
        context: ToolContext<'b>,
    ) -> BoxFuture<'r, ToolResult>
    where
        'a: 'r,
        'b: 'r,
        Self: 'r,
    {
        Box::pin(async move {
            self.execute_with_runtime(input, context)
                .await
                .map(|(o, _)| o)
        })
    }
}
type Runners = Arc<Atom<HashMap<Box<str>, RemoteRunner>>>;
pub struct RunnerHost {
    endpoint: Box<str>,
    runners: Runners,
    accept: nanocode_executor::JoinHandle<()>,
}
impl fmt::Debug for RunnerHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunnerHost")
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}
impl Drop for RunnerHost {
    fn drop(&mut self) {
        self.accept.abort();
    }
}
impl RunnerHost {
    pub async fn bind(address: impl ToSocketAddrs) -> Result<Self, AttachmentError> {
        let listener = TcpListener::bind(address).await.map_err(transport_err)?;
        let addr = listener.local_addr().map_err(transport_err)?;
        let runners = Runners::default();
        let accept = nanocode_platform::spawn_task(accept_runners(listener, Arc::clone(&runners)));
        Ok(Self {
            endpoint: format!("ws://{addr}/").into(),
            runners,
            accept,
        })
    }
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }
    pub fn runner(
        &self,
        namespace: impl Into<String>,
        bearer: impl Into<String>,
    ) -> Result<RemoteRunner, AttachmentError> {
        let runner = RemoteRunner::new(namespace)?;
        let bearer = bearer.into();
        if bearer.trim().is_empty() {
            return Err(AttachmentError::Authentication(
                "bearer credential must not be empty".into(),
            ));
        }
        self.runners.modify(|runners| {
            if runners
                .values()
                .any(|r| r.namespace() == runner.namespace())
            {
                return Err(catalog_err(format!(
                    "runner namespace `{}` is already registered",
                    runner.namespace()
                )));
            }
            if runners.contains_key(bearer.as_str()) {
                return Err(AttachmentError::Authentication(
                    "bearer credential is already assigned to another runner".into(),
                ));
            }
            runners.insert(bearer.as_str().into(), runner.clone());
            Ok(())
        })?;
        Ok(runner)
    }
}
async fn accept_runners(listener: TcpListener, runners: Runners) {
    let mut connections = nanocode_executor::JoinSet::new();
    loop {
        nanocode_sync::select! {
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    nanocode_platform::spawn_joined(&mut connections, serve_socket(stream, Arc::clone(&runners)));
                }
                Err(error) => nanocode_trace::warn!(target: T, %error, "runner host accept failed"),
            },
        }
    }
}
async fn serve_socket(stream: TcpStream, runners: Runners) {
    if let Err(error) = stream.set_nodelay(true) {
        nanocode_trace::warn!(target: T, %error, "runner socket nodelay failed");
    }
    let mut runner = None;
    let auth = |req: &Request, res: Response| {
        let found = extract_bearer_auth(req.headers())
            .0
            .and_then(|b| runners.read(|r| r.get(b).cloned()));
        if let Some(found) = found {
            runner = Some(found);
            Ok(res)
        } else {
            let mut rej = ErrorResponse::new(Some("unknown runner credential".into()));
            *rej.status_mut() = StatusCode::UNAUTHORIZED;
            Err(rej)
        }
    };
    let socket = match nanocode_platform::timeout(
        driver::HANDSHAKE_TIMEOUT,
        nanocode_websocket::accept_hdr_async(stream, auth),
    )
    .await
    .map_err(transport_err)
    .and_then(|r| r.map_err(transport_err))
    {
        Ok(s) => s,
        Err(error) => {
            nanocode_trace::info!(target: T, %error, "runner handshake rejected");
            return;
        }
    };
    let Some(runner) = runner else { return };
    let mut frames = TextFrames(socket);
    let close = match runner.serve(&mut frames).await {
        Ok(()) => None,
        Err(error) => {
            nanocode_trace::warn!(target: T, namespace = runner.namespace(), %error, "runner connection ended");
            let msg = error.to_string();
            let reason = &msg[..msg.floor_char_boundary(WEBSOCKET_CLOSE_REASON_LIMIT)];
            Some(CloseFrame {
                code: if matches!(
                    error,
                    AttachmentError::Catalog(_) | AttachmentError::Fenced(_)
                ) {
                    CloseCode::Policy
                } else {
                    CloseCode::Error
                },
                reason: reason.to_owned().into(),
            })
        }
    };
    let _ = frames.0.close(close).await;
}
fn parse_catalog(
    namespace: &str,
    tools: &Value,
) -> Result<Arc<[Arc<RemoteSpec>]>, AttachmentError> {
    let entries: Vec<CatalogEntry> = serde_json::from_value(tools.clone()).map_err(catalog_err)?;
    crate::host::validate_public_tool_catalog_names(entries.iter().map(|e| e.definition.name()))
        .map_err(catalog_err)?;
    if entries
        .iter()
        .any(|e| e.timeout_ms == 0 || e.timeout_ms > JSON_SAFE_INTEGER_MAX)
    {
        return Err(catalog_err("invalid tool timeout"));
    }
    entries
        .into_iter()
        .map(|entry| {
            let remote_name: Box<str> = entry.definition.name().into();
            let name = format!("{namespace}{NAMESPACE_SEPARATOR}{remote_name}");
            if name.len() > PUBLIC_TOOL_NAME_LIMIT {
                return Err(catalog_err(format!(
                    "namespaced tool name `{name}` exceeds {PUBLIC_TOOL_NAME_LIMIT} bytes"
                )));
            }
            let definition = match entry.definition {
                ToolDefinition::Function {
                    description,
                    strict,
                    parameters,
                    output_schema,
                    ..
                } => {
                    let mut d = ToolDefinition::function(name, description, parameters);
                    if strict {
                        d = d.with_strict_parameters();
                    }
                    if let Some(s) = output_schema {
                        d = d.with_output_schema(s);
                    }
                    d
                }
                ToolDefinition::Custom {
                    description,
                    format,
                    ..
                } => ToolDefinition::custom(name, description, format),
                d => {
                    return Err(catalog_err(format!(
                        "attached tool `{}` has an unsupported definition",
                        d.name()
                    )));
                }
            };
            let routing = entry
                .routing
                .map(|r| {
                    nanocode_tool_host::WorkspaceToolRouting::from_wire(&r).ok_or_else(|| {
                        catalog_err(format!(
                            "attached tool `{remote_name}` has unknown routing `{r}`"
                        ))
                    })
                })
                .transpose()?;
            Ok(Arc::new(RemoteSpec {
                remote_name,
                definition,
                parallel_safe: entry.parallel_safe,
                timeout_ms: entry.timeout_ms,
                routing,
            }))
        })
        .collect()
}
fn parse_frame(text: &str) -> Result<RunnerFrame, AttachmentError> {
    serde_json::from_str(text)
        .map_err(|e| AttachmentError::Fenced(format!("invalid runner frame: {e}").into()))
}
async fn send_text<T: Sink<String, Error = E> + Unpin, E: fmt::Display>(
    t: &mut T,
    frame: String,
) -> Result<(), AttachmentError> {
    t.send(frame).await.map_err(transport_err)
}
pub struct RunnerConnection(nanocode_executor::JoinHandle<()>);
impl Drop for RunnerConnection {
    fn drop(&mut self) {
        self.0.abort();
    }
}
pub(crate) type DialedSocket =
    nanocode_websocket::WebSocketStream<nanocode_websocket::MaybeTlsStream<TcpStream>>;
struct ConnectionLease {
    inner: Arc<Inner>,
    generation: u64,
}
impl Drop for ConnectionLease {
    fn drop(&mut self) {
        self.inner.detach(self.generation);
    }
}
