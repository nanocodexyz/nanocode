use std::{
    borrow::Cow,
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use nanocode_executor::{AbortHandle, JoinHandle, TcpListener, TcpStream};
use nanocode_http::types::{HeaderMap, HeaderValue, Request, Response, StatusCode, header};
use nanocode_sync::{Atom, SinkExt, StreamExt, mpsc, watch};
use nanocode_trace::{Instrument as _, Span, debug, info, info_span, warn};
use nanocode_url::Url;
use nanocode_websocket::{
    CloseCode, CloseFrame, Connector, IntoClientRequest, MaybeTlsStream, Message, Utf8Bytes,
    WebSocketStream, client_async_tls_with_config, server,
};
use serde_json::{Value, json};

use super::{
    AttachmentCallOutcome, AttachmentError, AttachmentEvent, AttachmentMetadata, AttachmentStatus,
    extract_bearer_auth, now_ms,
    protocol::{
        self, AttachmentCall, CommandStatus, DiagnosticStage, EndpointFrame, ReceiptTiming,
        RunnerFrame,
    },
    transport_err, valid_safe_identifier,
};
use crate::prepared::{PreparedToolCall, PreparedToolError, PreparedToolRuntime};

pub(crate) use nanocode_tool_host::attachment::ATTACHMENT_REVOKED_REASON;

pub(crate) const INITIAL_TRANSPORT_BACKOFF: Duration = Duration::from_millis(100);
pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const STABLE_CONNECTION: Duration = Duration::from_secs(30);
pub(crate) const MAX_TRANSPORT_BACKOFF: Duration = Duration::from_secs(5);

const PONG_TIMEOUT: Duration = Duration::from_secs(10);
const HEARTBEAT_TIMEOUT_REASON: &str = "attachment heartbeat timed out";
const MAX_REJECTED_BACKOFF: Duration = Duration::from_secs(60);
const MAX_SERVICE_BACKOFF: Duration = Duration::from_secs(2);
const FAST_SERVICE_WINDOW: Duration = Duration::from_secs(30);
const T: &str = "nanocode_code_mode::attachment";

pub(crate) async fn tls_connector<T>(req: &Request<T>) -> std::io::Result<Connector> {
    if req.uri().scheme_str() != Some("wss") {
        return Ok(Connector::Plain);
    }
    Ok(Connector::Rustls(
        nanocode_tls::native_client_config().await?,
    ))
}

pub(crate) struct Config {
    pub(crate) endpoint: Url,
    pub(crate) listener: Option<TcpListener>,
    pub(crate) authorization: Box<str>,
    pub(crate) tools: Value,
    pub(crate) metadata: Option<AttachmentMetadata>,
}

pub(crate) enum Command {
    Detach,
}

#[derive(Clone, Copy)]
pub(crate) enum Failure {
    Transport,
    Service { retry_after: Option<Duration> },
    Rejected { retry_after: Option<Duration> },
}

impl Failure {
    pub(crate) fn delay(self, backoff: &mut Duration, outage: Option<Instant>) -> Duration {
        let cap = match self {
            Self::Transport => MAX_TRANSPORT_BACKOFF,
            Self::Service { .. } if outage.is_some_and(|s| s.elapsed() < FAST_SERVICE_WINDOW) => {
                MAX_SERVICE_BACKOFF
            }
            Self::Service { .. } => MAX_TRANSPORT_BACKOFF,
            Self::Rejected { .. } => MAX_REJECTED_BACKOFF,
        };
        let scheduled = (*backoff).min(cap);
        *backoff = (scheduled * 2).min(cap);
        match self {
            Self::Service {
                retry_after: Some(a),
            }
            | Self::Rejected {
                retry_after: Some(a),
            } => scheduled.max(a),
            _ => scheduled,
        }
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn pending_counts(journal: &HashMap<Box<str>, RetainedCall>) -> (usize, usize) {
    let running = journal
        .values()
        .filter(|c| matches!(c.progress, Progress::Running(_)))
        .count();
    let receipts = journal.values().filter(|c| c.receipt().is_some()).count();
    (running, receipts)
}

pub(crate) async fn run(
    config: Config,
    runtime: Arc<PreparedToolRuntime>,
    mut commands: mpsc::Receiver<Command>,
    events: mpsc::Sender<AttachmentEvent>,
    status: watch::Sender<AttachmentStatus>,
    closed: watch::Sender<Option<Result<(), AttachmentError>>>,
) {
    let runtime_id = nanocode_platform::uuid_v4().to_string();
    let mut active: Vec<JoinHandle<()>> = Vec::new();
    let mut journal: HashMap<Box<str>, RetainedCall> = HashMap::new();
    let (completed_tx, mut completed_rx) = mpsc::unbounded_channel::<Completion>();
    let (mut backoff, mut attempt, mut prev_delay) =
        (INITIAL_TRANSPORT_BACKOFF, 0_u64, Duration::ZERO);
    let mut service_outage: Option<Instant> = None;

    let terminal = loop {
        attempt = attempt.saturating_add(1);
        let conn_id = nanocode_platform::uuid_v4().to_string();
        let span = info_span!(
            target: T, "attachment.connection",
            runtime_id = runtime_id.as_str(), client_connection_id = conn_id.as_str(),
            attempt, reconnect_delay_ms = prev_delay.as_millis() as u64,
        );
        let _ = status.send(AttachmentStatus::Connecting);
        span.in_scope(|| emit(&events, AttachmentEvent::Connecting));
        let req = match build_request(&config, &conn_id, &runtime_id) {
            Ok(r) => r,
            Err(e) => break Err(e),
        };
        let connect_started = Instant::now();
        let connected = if let Some(listener) = &config.listener {
            nanocode_sync::select! {
                _ = commands.recv() => break Ok(()),
                accepted = accept_runner(listener, &config.authorization, &events) => Ok(accepted),
            }
        } else {
            nanocode_sync::select! {
                cmd = commands.recv() => match cmd { Some(Command::Detach) | None => break Ok(()) },
                res = nanocode_platform::timeout(Duration::from_secs(5), dial_ws(req, connect_started).instrument(span.clone())) => res,
            }
        };
        let socket = match connected {
            Ok(Ok((socket, response))) => {
                let req_id = response
                    .headers()
                    .get("x-nanocode-request-id")
                    .and_then(|v| v.to_str().ok())
                    .and_then(safe_uuid)
                    .unwrap_or_default();
                info!(
                    target: T, stage = "attachment.websocket_connected", duration_ms = ms(connect_started.elapsed()),
                    runtime_id = runtime_id.as_str(), client_connection_id = conn_id.as_str(), attempt, request_id = req_id,
                    "attachment WebSocket connected"
                );
                socket
            }
            Ok(Err(nanocode_websocket::Error::Http(r)))
                if matches!(r.status().as_u16(), 401 | 403) =>
            {
                span.in_scope(|| warn!(target: T, stage = "attachment.socket.rejected", reason_code = "authentication_rejected", pending_calls = active.len(), "attachment connection rejected"));
                break Err(AttachmentError::Authentication(
                    "endpoint rejected the bearer credential".into(),
                ));
            }
            Ok(Err(nanocode_websocket::Error::Http(r))) if r.status().as_u16() == 410 => {
                span.in_scope(|| warn!(target: T, stage = "attachment.socket.rejected", reason_code = "attachment_revoked", pending_calls = active.len(), "attachment permanently revoked"));
                break Err(AttachmentError::Fenced(ATTACHMENT_REVOKED_REASON.into()));
            }
            other => {
                let (failure, http_status) = match &other {
                    Ok(Err(nanocode_websocket::Error::Http(r))) => {
                        let code = r.status().as_u16();
                        let ra = retry_after(r.headers());
                        let f = if (500..=599).contains(&code) {
                            Failure::Service { retry_after: ra }
                        } else {
                            Failure::Rejected { retry_after: ra }
                        };
                        (f, Some(code))
                    }
                    _ => (Failure::Transport, None),
                };
                let outage_ms = if matches!(failure, Failure::Service { .. }) {
                    Some(
                        service_outage
                            .get_or_insert_with(Instant::now)
                            .elapsed()
                            .as_millis() as u64,
                    )
                } else {
                    service_outage = None;
                    None
                };
                let delay = failure.delay(&mut backoff, service_outage);
                let reason_code = match failure {
                    Failure::Service { .. } => "service_unavailable",
                    Failure::Rejected { .. } => "http_rejected",
                    Failure::Transport if other.is_err() => "connect_timeout",
                    Failure::Transport => "connect_failure",
                };
                let retry_after_ms = match failure {
                    Failure::Service {
                        retry_after: Some(a),
                    }
                    | Failure::Rejected {
                        retry_after: Some(a),
                    } => Some(a.as_millis() as u64),
                    _ => None,
                };
                span.in_scope(|| warn!(
                    target: T, stage = "attachment.socket.connect_failed", reason_code, http_status,
                    retry_after_ms, service_outage_ms = outage_ms, reconnect_delay_ms = delay.as_millis() as u64,
                    pending_calls = active.len(), "attachment connection attempt failed"
                ));
                let _ = status.send(AttachmentStatus::Disconnected);
                emit(
                    &events,
                    AttachmentEvent::Retrying {
                        reason: reason_code.into(),
                        delay_ms: delay.as_millis() as u64,
                    },
                );
                prev_delay = delay;
                if wait_backoff(&mut commands, delay).await {
                    break Ok(());
                }
                continue;
            }
        };
        service_outage = None;
        let connected_at = Instant::now();
        let mut sess = Session {
            socket,
            config: &config,
            runtime_id: &runtime_id,
            conn_id: &conn_id,
            runtime: &runtime,
            events: &events,
            status: &status,
            active: &mut active,
            journal: &mut journal,
            completed_tx: &completed_tx,
            completed_rx: &mut completed_rx,
            commands: &mut commands,
        };
        let end = sess.run().instrument(span.clone()).await;
        if matches!(*status.borrow(), AttachmentStatus::Ready)
            && connected_at.elapsed() >= STABLE_CONNECTION
        {
            backoff = INITIAL_TRANSPORT_BACKOFF;
        }
        let delay = matches!(
            end,
            ConnectionEnd::Failed(_)
                | ConnectionEnd::Disconnected
                | ConnectionEnd::HeartbeatTimeout
        )
        .then(|| Failure::Transport.delay(&mut backoff, None));
        span.in_scope(|| {
            if let ConnectionEnd::Failed(error) | ConnectionEnd::DetachFailed(error) = &end {
                debug!(target: T, %error, "attachment transport ended");
            }
            info!(
                target: T, stage = "attachment.socket.closed", reason_code = end.reason_code(),
                pending_calls = active.iter().filter(|t| !t.is_finished()).count(),
                reconnect_delay_ms = delay.map(|d| d.as_millis() as u64), "attachment connection ended"
            );
        });
        match end {
            ConnectionEnd::Detached => break Ok(()),
            ConnectionEnd::DetachFailed(e) => break Err(e),
            ConnectionEnd::Rejected(reason) => {
                let _ = status.send(AttachmentStatus::Fenced);
                emit(
                    &events,
                    AttachmentEvent::Fenced {
                        reason: reason.clone(),
                    },
                );
                break Err(AttachmentError::Fenced(reason));
            }
            ConnectionEnd::Failed(_)
            | ConnectionEnd::Disconnected
            | ConnectionEnd::HeartbeatTimeout => {
                let _ = status.send(AttachmentStatus::Disconnected);
                let delay = delay.unwrap_or(MAX_TRANSPORT_BACKOFF);
                emit(
                    &events,
                    AttachmentEvent::Retrying {
                        reason: end.reason_code().into(),
                        delay_ms: delay.as_millis() as u64,
                    },
                );
                prev_delay = delay;
                if wait_backoff(&mut commands, delay).await {
                    break Ok(());
                }
            }
        }
    };

    let _ = status.send(
        if matches!(
            terminal,
            Err(AttachmentError::Authentication(_) | AttachmentError::Fenced(_))
        ) {
            AttachmentStatus::Fenced
        } else {
            AttachmentStatus::Disconnected
        },
    );
    shutdown_calls(&mut active).await;
    runtime.shutdown().await;
    if terminal.is_ok() {
        emit(
            &events,
            AttachmentEvent::Detached {
                reason: "closed".into(),
            },
        );
    }
    let _ = closed.send(Some(terminal));
}

async fn dial_ws(
    req: Request<()>,
    started: Instant,
) -> Result<
    (
        WebSocketStream<MaybeTlsStream<TcpStream>>,
        Response<Option<Vec<u8>>>,
    ),
    nanocode_websocket::Error,
> {
    let connector = tls_connector(&req).await?;
    info!(target: T, stage = "attachment.socket.trust", elapsed_ms = ms(started.elapsed()), "attachment TLS trust ready");
    let host = req.uri().host().ok_or(nanocode_websocket::Error::Url(
        nanocode_websocket::UrlError::NoHostName,
    ))?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let port = req
        .uri()
        .port_u16()
        .unwrap_or(if matches!(connector, Connector::Rustls(_)) {
            443
        } else {
            80
        });
    let t = Instant::now();
    let addrs: Vec<_> = nanocode_executor::lookup_host((host, port))
        .await?
        .collect();
    info!(target: T, stage = "attachment.socket.resolved", duration_ms = ms(t.elapsed()), elapsed_ms = ms(started.elapsed()), "attachment address resolved");
    let t = Instant::now();
    let stream = TcpStream::connect(addrs.as_slice()).await?;
    stream.set_nodelay(true)?;
    info!(target: T, stage = "attachment.socket.tcp", duration_ms = ms(t.elapsed()), elapsed_ms = ms(started.elapsed()), "attachment TCP connected");
    let t = Instant::now();
    let upgraded = client_async_tls_with_config(req, stream, None, connector).await;
    info!(
        target: T, stage = "attachment.socket.tls_upgrade", duration_ms = ms(t.elapsed()),
        reason_code = if upgraded.is_ok() { "connected" } else { "tls_upgrade_failure" },
        "attachment TLS and upgrade finished"
    );
    upgraded
}

fn build_request(
    config: &Config,
    conn_id: &str,
    runtime_id: &str,
) -> Result<Request<()>, AttachmentError> {
    let mut req = config
        .endpoint
        .as_str()
        .into_client_request()
        .map_err(transport_err)?;
    let mut auth = HeaderValue::from_str(&config.authorization)
        .map_err(|_| AttachmentError::Authentication("invalid bearer credential".into()))?;
    auth.set_sensitive(true);
    req.headers_mut().insert(header::AUTHORIZATION, auth);
    req.headers_mut().insert(
        "x-nanocode-request-id",
        HeaderValue::from_str(conn_id).map_err(|_| transport_err("invalid connection identity"))?,
    );
    if config.endpoint.path() == "/v1/account/tool-host"
        && let Some(m) = config
            .metadata
            .as_ref()
            .and_then(AttachmentMetadata::attached_machine)
    {
        req.headers_mut().insert(
            "x-nanocode-hand-machine-id",
            HeaderValue::from_str(m.id()).map_err(|_| transport_err("invalid machine identity"))?,
        );
        req.headers_mut().insert(
            "x-nanocode-hand-runtime-id",
            HeaderValue::from_str(runtime_id)
                .map_err(|_| transport_err("invalid runtime identity"))?,
        );
    }
    Ok(req)
}

fn safe_uuid(value: &str) -> Option<String> {
    nanocode_platform::Uuid::parse_str(value)
        .ok()
        .filter(|id| {
            id.get_version_num() == 4 && id.get_variant() == nanocode_platform::Variant::Rfc9562
        })
        .map(|id| id.to_string())
}

fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let val = headers.get(header::RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(secs) = val.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let at = nanocode_platform::parse_http_date(val).ok()?;
    Some(
        at.duration_since(SystemTime::now())
            .unwrap_or(Duration::ZERO),
    )
}

async fn wait_backoff(commands: &mut mpsc::Receiver<Command>, delay: Duration) -> bool {
    nanocode_sync::select! {
        _ = nanocode_platform::sleep(delay) => false,
        cmd = commands.recv() => matches!(cmd, Some(Command::Detach) | None),
    }
}

enum ConnectionEnd {
    Detached,
    DetachFailed(AttachmentError),
    Disconnected,
    HeartbeatTimeout,
    Failed(AttachmentError),
    Rejected(Box<str>),
}

impl ConnectionEnd {
    const fn reason_code(&self) -> &'static str {
        match self {
            Self::Detached => "detached",
            Self::DetachFailed(_) => "detach_transport_failure",
            Self::Disconnected => "remote_disconnect",
            Self::HeartbeatTimeout => "heartbeat_timeout",
            Self::Failed(_) => "transport_failure",
            Self::Rejected(_) => "protocol_rejected",
        }
    }
}

enum Completion {
    Diagnostic {
        call_id: Box<str>,
        timing: Arc<Atom<CallClock>>,
    },
    Result {
        call_id: Box<str>,
        outcome: Value,
    },
}

#[derive(Clone)]
struct CallClock {
    received: Instant,
    task_started: Option<Instant>,
    execution_started: Option<Instant>,
    execution_finished: Option<Instant>,
    result_queued: Option<Instant>,
    diagnostics_sent: u8,
    span: Span,
}

impl CallClock {
    fn received() -> Arc<Atom<Self>> {
        Arc::new(Atom::new(Self {
            received: Instant::now(),
            task_started: None,
            execution_started: None,
            execution_finished: None,
            result_queued: None,
            diagnostics_sent: 0,
            span: Span::current(),
        }))
    }

    fn snapshot(&self, now: Instant) -> ReceiptTiming {
        let started = self
            .execution_started
            .unwrap_or(self.task_started.unwrap_or(now));
        let finished = self.execution_finished.unwrap_or(now);
        let queued = self.result_queued.unwrap_or(now);
        let diff = |a: Instant, b: Instant| ms(a.saturating_duration_since(b));
        ReceiptTiming {
            scheduler_ms: diff(started, self.received),
            execution_gate_ms: 0.0,
            execution_ms: if self.execution_started.is_some() {
                diff(finished, started)
            } else {
                0.0
            },
            result_encode_ms: if self.execution_finished.is_some() {
                diff(queued, finished)
            } else {
                0.0
            },
            result_queue_ms: if self.result_queued.is_some() {
                diff(now, queued)
            } else {
                0.0
            },
            host_elapsed_ms: diff(now, self.received),
        }
    }
}

struct RetainedCall {
    identity: CallIdentity,
    timing: Arc<Atom<CallClock>>,
    progress: Progress,
}

enum Progress {
    Running(AbortHandle),
    Pending,
    Settled(Utf8Bytes),
}

impl RetainedCall {
    fn finish(&mut self, outcome: &Value) -> Result<Utf8Bytes, AttachmentError> {
        if let Progress::Settled(r) = &self.progress {
            return Ok(r.clone());
        }
        let receipt = Utf8Bytes::from(encode_result(
            &self.identity.call_id,
            outcome,
            &self.timing,
        )?);
        self.progress = Progress::Settled(receipt.clone());
        let span = self.timing.read(|c| c.span.clone());
        span.in_scope(|| info!(target: T, stage = "attachment.result_retained", transport_call_id = self.identity.call_id.as_ref(), "attachment terminal receipt retained"));
        Ok(receipt)
    }
    const fn receipt(&self) -> Option<&Utf8Bytes> {
        match &self.progress {
            Progress::Settled(r) => Some(r),
            _ => None,
        }
    }
    fn take_task(&mut self) -> Option<AbortHandle> {
        match std::mem::replace(&mut self.progress, Progress::Pending) {
            Progress::Running(t) => Some(t),
            other => {
                self.progress = other;
                None
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Drain {
    Attached,
    Requested,
    Acknowledged,
}

async fn shutdown_calls(active: &mut Vec<JoinHandle<()>>) {
    for t in active.iter() {
        t.abort();
    }
    for t in active.drain(..) {
        let _ = t.await;
    }
}

struct TaskEvents {
    call: Option<CallEvents>,
    events: mpsc::Sender<AttachmentEvent>,
}
impl Drop for TaskEvents {
    fn drop(&mut self) {
        if let Some(call) = self.call.take() {
            call.complete(&self.events, AttachmentCallOutcome::Ambiguous);
        }
    }
}

struct CallEvents {
    call_id: Box<str>,
    span: Span,
    started_at: Instant,
}
impl CallEvents {
    fn begin(
        events: &mpsc::Sender<AttachmentEvent>,
        call_id: Box<str>,
        name: Box<str>,
        attachment_id: Option<&str>,
    ) -> Self {
        let span = info_span!(
            target: T, "attachment.call", otel.kind = "server",
            otel.status_code = nanocode_trace::field::Empty, attachment.id = nanocode_trace::field::Empty,
            tool.name = name.as_ref(), tool.call_id = call_id.as_ref(),
            status = nanocode_trace::field::Empty, duration_ns = nanocode_trace::field::Empty,
        );
        if let Some(id) = attachment_id {
            span.record("attachment.id", id);
        }
        span.in_scope(
            || info!(target: T, stage = "attachment.call.started", "attachment call started"),
        );
        emit(
            events,
            AttachmentEvent::CallStarted {
                call_id: call_id.clone(),
                name,
            },
        );
        Self {
            call_id,
            span,
            started_at: Instant::now(),
        }
    }

    fn complete(self, events: &mpsc::Sender<AttachmentEvent>, outcome: AttachmentCallOutcome) {
        let dur = u64::try_from(self.started_at.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.span.record("status", outcome.as_str());
        self.span.record(
            "otel.status_code",
            if matches!(outcome, AttachmentCallOutcome::Completed) {
                "OK"
            } else {
                "ERROR"
            },
        );
        self.span.record("duration_ns", dur);
        self.span.in_scope(|| {
            if matches!(
                outcome,
                AttachmentCallOutcome::Unavailable | AttachmentCallOutcome::Ambiguous
            ) {
                warn!(target: T, stage = "attachment.call.completed", "attachment call completed");
            } else {
                info!(target: T, stage = "attachment.call.completed", "attachment call completed");
            }
        });
        emit(
            events,
            AttachmentEvent::CallCompleted {
                call_id: self.call_id,
                outcome,
            },
        );
    }
}

#[derive(Clone, PartialEq)]
struct CallIdentity {
    session_id: Box<str>,
    turn_id: Option<Box<str>>,
    call_id: Box<str>,
    model: Box<str>,
    name: Box<str>,
    input: Value,
    output_token_budget: u64,
    output_byte_budget: u64,
    deadline_at: u64,
}

struct ExecutionPhase<'a> {
    timing: &'a Arc<Atom<CallClock>>,
    completed: &'a mpsc::UnboundedSender<Completion>,
    call_id: &'a str,
}
impl<'a> ExecutionPhase<'a> {
    fn start(
        timing: &'a Arc<Atom<CallClock>>,
        completed: &'a mpsc::UnboundedSender<Completion>,
        call_id: &'a str,
    ) -> Self {
        let now = Instant::now();
        timing.update(|c| c.execution_started = Some(now));
        let p = Self {
            timing,
            completed,
            call_id,
        };
        p.record(DiagnosticStage::ExecutionStarted);
        p
    }
    fn record(&self, stage: DiagnosticStage) {
        let c = self.timing.get();
        let elapsed_ms = ms(c.received.elapsed()).min(9_007_199_254_740_991.0);
        c.span.in_scope(
            || info!(target: T, stage = stage.name(), elapsed_ms, "attachment execution phase"),
        );
        let _ = self.completed.send(Completion::Diagnostic {
            call_id: self.call_id.into(),
            timing: self.timing.clone(),
        });
    }
}
impl Drop for ExecutionPhase<'_> {
    fn drop(&mut self) {
        let now = Instant::now();
        self.timing.update(|c| c.execution_finished = Some(now));
        self.record(DiagnosticStage::ExecutionFinished);
    }
}

struct Session<'a, S> {
    socket: WebSocketStream<S>,
    config: &'a Config,
    runtime_id: &'a str,
    conn_id: &'a str,
    runtime: &'a Arc<PreparedToolRuntime>,
    events: &'a mpsc::Sender<AttachmentEvent>,
    status: &'a watch::Sender<AttachmentStatus>,
    active: &'a mut Vec<JoinHandle<()>>,
    journal: &'a mut HashMap<Box<str>, RetainedCall>,
    completed_tx: &'a mpsc::UnboundedSender<Completion>,
    completed_rx: &'a mut mpsc::UnboundedReceiver<Completion>,
    commands: &'a mut mpsc::Receiver<Command>,
}

impl<S: nanocode_io::AsyncRead + nanocode_io::AsyncWrite + Unpin> Session<'_, S> {
    fn drain_completed(&mut self) -> Result<(), AttachmentError> {
        while let Ok(comp) = self.completed_rx.try_recv() {
            if let Completion::Result { call_id, outcome } = comp
                && let Some(call) = self.journal.get_mut(&call_id)
            {
                call.finish(&outcome)?;
            }
        }
        Ok(())
    }

    fn spawn_call(
        &mut self,
        id: CallIdentity,
        timing: Arc<Atom<CallClock>>,
        tool_timeout: u64,
        call_events: CallEvents,
    ) -> AbortHandle {
        let runtime = Arc::clone(self.runtime);
        let task_span = call_events.span.clone();
        let completed = self.completed_tx.clone();
        let mut events = TaskEvents {
            call: Some(call_events),
            events: self.events.clone(),
        };
        let task = nanocode_platform::spawn_task(
            async move {
                let started = Instant::now();
                timing.update(|c| c.task_started = Some(started));
                let remaining = id.deadline_at.saturating_sub(now_ms());
                let (outcome, observed) = if remaining == 0 {
                    (
                        unavailable("tool deadline elapsed before execution"),
                        AttachmentCallOutcome::Unavailable,
                    )
                } else {
                    let call = PreparedToolCall {
                        model: id.model.to_string(),
                        session_id: id.session_id.to_string(),
                        turn_id: id.turn_id.as_deref().map(str::to_owned),
                        call_id: id.call_id.to_string(),
                        name: id.name.to_string(),
                        input: id.input.clone(),
                        output_token_budget: if id.output_token_budget
                            == protocol::JSON_SAFE_INTEGER_MAX
                        {
                            crate::contract::DEFAULT_TOOL_OUTPUT_TOKENS
                        } else {
                            id.output_token_budget as usize
                        },
                    };
                    let exec = async {
                        let _phase = ExecutionPhase::start(&timing, &completed, &id.call_id);
                        runtime.execute(call).await
                    };
                    match nanocode_platform::timeout(
                        Duration::from_millis(remaining.min(tool_timeout)),
                        exec,
                    )
                    .await
                    {
                        Ok(Ok(out)) => match serde_json::to_value(out) {
                            Ok(val)
                                if serde_json::to_vec(&val)
                                    .is_ok_and(|b| b.len() as u64 <= id.output_byte_budget) =>
                            {
                                (
                                    json!({"status": "completed", "output": val}),
                                    AttachmentCallOutcome::Completed,
                                )
                            }
                            Ok(_) => bounded_completed_failure(
                                "tool output exceeded byte budget",
                                id.output_byte_budget,
                            ),
                            Err(_) => (
                                ambiguous("tool output could not be encoded"),
                                AttachmentCallOutcome::Ambiguous,
                            ),
                        },
                        Ok(Err(e @ PreparedToolError::InvalidOutput(_))) => {
                            (ambiguous(&e.to_string()), AttachmentCallOutcome::Ambiguous)
                        }
                        Ok(Err(e)) => (
                            unavailable(&e.to_string()),
                            AttachmentCallOutcome::Unavailable,
                        ),
                        Err(_) => (
                            ambiguous("tool deadline elapsed"),
                            AttachmentCallOutcome::Ambiguous,
                        ),
                    }
                };
                if let Some(call) = events.call.take() {
                    call.complete(&events.events, observed);
                }
                let queued = Instant::now();
                timing.update(|c| c.result_queued = Some(queued));
                let _ = completed.send(Completion::Result {
                    call_id: id.call_id,
                    outcome,
                });
            }
            .instrument(task_span),
        );
        let abort = task.abort_handle();
        self.active.push(task);
        abort
    }

    async fn run(&mut self) -> ConnectionEnd {
        let cat_started = Instant::now();
        let catalog_frame = RunnerFrame::Catalog {
            capabilities: vec!["turn_metadata".into()],
            runtime_id: self.runtime_id.into(),
            command_recovery: true,
            turn_lifecycle: true,
            diagnostics: Some(true),
            connection_id: Some(self.conn_id.into()),
            tools: Cow::Borrowed(&self.config.tools),
            machines: self
                .config
                .metadata
                .as_ref()
                .and_then(AttachmentMetadata::attached_machine)
                .map(|m| Cow::Borrowed(std::slice::from_ref(m))),
            attachment_id: self
                .config
                .metadata
                .as_ref()
                .map(|m| m.attachment_id().into()),
        };
        if let Err(e) = send_frame(&mut self.socket, &catalog_frame, true).await {
            return ConnectionEnd::Failed(e);
        }
        let cat_sent = Instant::now();
        info!(target: T, stage = "attachment.catalog_sent", duration_ms = ms(cat_sent.duration_since(cat_started)), "attachment catalog sent");
        match next_handshake_frame(&mut self.socket, self.commands).await {
            Ok(EndpointFrame::Ready {}) => {}
            Ok(f) => {
                return reject(
                    &mut self.socket,
                    format!("expected ready after catalog, received {}", f.kind()),
                )
                .await;
            }
            Err(ConnectionEnd::Rejected(r)) => return reject(&mut self.socket, r).await,
            Err(end) => return end,
        }
        info!(target: T, stage = "attachment.catalog_ready", send_ms = ms(cat_sent.duration_since(cat_started)), acknowledge_ms = ms(cat_sent.elapsed()), "attachment catalog acknowledged");
        emit(self.events, AttachmentEvent::Attached);
        let _ = self.status.send(AttachmentStatus::Ready);
        emit(
            self.events,
            AttachmentEvent::CatalogPublished {
                tool_count: self.config.tools.as_array().map_or(0, Vec::len),
            },
        );

        if let Err(e) = self.drain_completed() {
            return ConnectionEnd::Failed(e);
        }
        for call in self.journal.values() {
            if let Some(r) = call.receipt()
                && let Err(e) = send_retained(&mut self.socket, call, r, true).await
            {
                return ConnectionEnd::Failed(e);
            }
        }
        let mut heartbeat = nanocode_platform::interval_at(
            nanocode_platform::now() + protocol::HEARTBEAT_INTERVAL,
            protocol::HEARTBEAT_INTERVAL,
        );
        heartbeat.set_missed_tick_behavior(nanocode_platform::MissedTickBehavior::Delay);
        let mut pong_timeout = nanocode_platform::Sleep::after(PONG_TIMEOUT);
        let mut ping: Option<(Vec<u8>, Instant)> = None;
        let mut detach_deadline = nanocode_platform::Sleep::after(Duration::from_secs(10));
        let mut drain = Drain::Attached;

        let end = loop {
            if drain == Drain::Acknowledged && self.journal.is_empty() {
                break ConnectionEnd::Detached;
            }
            let detaching = drain != Drain::Attached;
            let fail = |e| {
                if detaching {
                    ConnectionEnd::DetachFailed(e)
                } else {
                    ConnectionEnd::Failed(e)
                }
            };
            nanocode_sync::select! {
                _ = self.commands.recv(), if drain == Drain::Attached => {
                    if let Err(e) = send_frame(&mut self.socket, &RunnerFrame::Drain {}, true).await {
                        break ConnectionEnd::DetachFailed(e);
                    }
                    let (pc, pr) = pending_counts(self.journal);
                    info!(target: T, stage = "attachment.drain_requested", pending_calls = pc, pending_receipts = pr, reason_code = "detach_requested", "attachment drain requested");
                    drain = Drain::Requested;
                    detach_deadline.reset(nanocode_platform::now() + Duration::from_secs(10));
                    shutdown_calls(self.active).await;
                    if let Err(e) = self.drain_completed() { return ConnectionEnd::DetachFailed(e); }
                    for call in self.journal.values_mut() {
                        let replayed = call.receipt().is_some();
                        let receipt = match call.finish(&ambiguous("attachment shut down during execution")) {
                            Ok(r) => r,
                            Err(e) => return ConnectionEnd::DetachFailed(e),
                        };
                        if let Err(e) = send_retained(&mut self.socket, call, &receipt, replayed).await {
                            return ConnectionEnd::DetachFailed(e);
                        }
                    }
                }
                _ = &mut detach_deadline, if detaching => break ConnectionEnd::Detached,
                _ = &mut pong_timeout, if ping.is_some() => {
                    let (pc, pr) = pending_counts(self.journal);
                    warn!(target: T, stage = "attachment.heartbeat_timeout", pending_calls = pc, pending_receipts = pr, reason_code = "heartbeat_timeout", "attachment heartbeat timed out");
                    break ConnectionEnd::HeartbeatTimeout;
                }
                _ = heartbeat.tick() => {
                    if ping.is_some() { break ConnectionEnd::HeartbeatTimeout; }
                    let nonce = nanocode_platform::uuid_v4().as_bytes().to_vec();
                    let started = Instant::now();
                    if let Err(e) = self.socket.send(Message::Ping(nonce.clone())).await.map_err(transport_err) {
                        break fail(e);
                    }
                    let (pc, pr) = pending_counts(self.journal);
                    info!(target: T, stage = "attachment.heartbeat_ping", pending_calls = pc, pending_receipts = pr, "attachment heartbeat sent");
                    ping = Some((nonce, started));
                    pong_timeout.reset(nanocode_platform::now() + PONG_TIMEOUT);
                }
                comp = self.completed_rx.recv() => if let Some(comp) = comp {
                    let sent = match comp {
                        Completion::Diagnostic { call_id, timing } => {
                            if !self.journal.contains_key(&call_id) { continue; }
                            send_diagnostics(&mut self.socket, &call_id, &timing, false).await
                        }
                        Completion::Result { call_id, outcome } => {
                            let Some(call) = self.journal.get_mut(&call_id) else { continue };
                            let replayed = call.receipt().is_some();
                            let receipt = match call.finish(&outcome) {
                                Ok(r) => r,
                                Err(e) => break ConnectionEnd::Failed(e),
                            };
                            send_retained(&mut self.socket, call, &receipt, replayed).await
                        }
                    };
                    if let Err(e) = sent { break fail(e); }
                },
                incoming = self.socket.next() => {
                    if let Some(Ok(Message::Pong(payload))) = &incoming {
                        if ping.as_ref().is_some_and(|(n, _)| n.as_slice() == payload.as_slice())
                            && let Some((_, started)) = ping.take()
                        {
                            let (pc, pr) = pending_counts(self.journal);
                            info!(target: T, stage = "attachment.transport_rtt", connection_id = self.conn_id, roundtrip_ms = ms(started.elapsed()), "established socket heartbeat roundtrip observed");
                            info!(target: T, stage = "attachment.heartbeat_pong", pending_calls = pc, pending_receipts = pr, "attachment heartbeat acknowledged");
                        }
                        continue;
                    }
                    let frame = match incoming_frame(&mut self.socket, incoming).await {
                        Ok(Some(f)) => f,
                        Ok(None) => continue,
                        Err(ConnectionEnd::Disconnected) if detaching => break ConnectionEnd::DetachFailed(transport_err("websocket closed while draining")),
                        Err(end) => break end,
                    };
                    if let Some(end) = self.handle_frame(frame, &mut drain).await {
                        break end;
                    }
                }
            }
        };

        let (pc, pr) = pending_counts(self.journal);
        info!(target: T, stage = "attachment.socket.pending_at_close", reason_code = end.reason_code(), pending_calls = pc, pending_receipts = pr, "attachment socket pending work at close");
        if matches!(end, ConnectionEnd::HeartbeatTimeout) {
            warn!(target: T, stage = "attachment.socket.close_sent", close_code = u16::from(CloseCode::Restart), reason_code = "heartbeat_timeout", "attachment close sent");
            let _ = nanocode_platform::timeout(
                Duration::from_secs(1),
                self.socket.close(Some(CloseFrame {
                    code: CloseCode::Restart,
                    reason: HEARTBEAT_TIMEOUT_REASON.into(),
                })),
            )
            .await;
        }
        let end = if drain != Drain::Attached {
            match end {
                ConnectionEnd::Disconnected => ConnectionEnd::DetachFailed(transport_err(
                    "websocket disconnected while draining",
                )),
                ConnectionEnd::HeartbeatTimeout => {
                    ConnectionEnd::DetachFailed(transport_err(HEARTBEAT_TIMEOUT_REASON))
                }
                ConnectionEnd::Failed(e) => ConnectionEnd::DetachFailed(e),
                other => other,
            }
        } else {
            end
        };
        match &end {
            ConnectionEnd::Detached => {
                let _ = self.socket.close(None).await;
            }
            ConnectionEnd::Rejected(reason) => policy_close(&mut self.socket, reason).await,
            _ => {}
        }
        end
    }

    async fn handle_frame(
        &mut self,
        frame: EndpointFrame,
        drain: &mut Drain,
    ) -> Option<ConnectionEnd> {
        match frame {
            EndpointFrame::Call(AttachmentCall {
                session_id,
                turn_id,
                call_id,
                model,
                name,
                input,
                output_token_budget,
                output_byte_budget,
                deadline_at,
            }) => {
                let timing = CallClock::received();
                if *drain == Drain::Acknowledged {
                    return Some(ConnectionEnd::Rejected(
                        "call received after drain barrier".into(),
                    ));
                }
                let identity = CallIdentity {
                    session_id: session_id.clone().into(),
                    turn_id: turn_id.clone().map(Into::into),
                    call_id: call_id.clone().into(),
                    model: model.into(),
                    name: name.clone().into(),
                    input,
                    output_token_budget,
                    output_byte_budget,
                    deadline_at,
                };
                if let Some(retained) = self.journal.get(call_id.as_str()) {
                    if retained.identity != identity {
                        return Some(ConnectionEnd::Rejected(
                            "call identity conflicts with retained command".into(),
                        ));
                    }
                    let sent = match retained.receipt() {
                        Some(r) => send_retained(&mut self.socket, retained, r, true).await,
                        None => {
                            send_frame(
                                &mut self.socket,
                                &RunnerFrame::Status {
                                    call_id: call_id.as_str().into(),
                                    state: CommandStatus::Running,
                                },
                                true,
                            )
                            .await
                        }
                    };
                    return sent.err().map(ConnectionEnd::Failed);
                }
                let phase_span = info_span!(
                    target: T, "attachment.call.phases", transport_call_id = call_id.as_str(),
                    session_id = session_id.as_str(),
                    host_turn_id = turn_id.as_deref().filter(|id| valid_safe_identifier(id, 256)).unwrap_or(""),
                );
                timing.update(|c| c.span = phase_span.clone());
                if let Err(e) = send_diagnostics(&mut self.socket, &call_id, &timing, false).await {
                    return Some(ConnectionEnd::Failed(e));
                }
                let call_events = CallEvents::begin(
                    self.events,
                    call_id.clone().into(),
                    name.clone().into(),
                    self.config
                        .metadata
                        .as_ref()
                        .map(AttachmentMetadata::attachment_id),
                );
                let tool_timeout = self.runtime.timeout_ms(&name).unwrap_or(0);
                self.active.retain(|t| !t.is_finished());
                let reason = if tool_timeout == 0 {
                    Some("tool is not in the pinned catalog")
                } else if deadline_at <= now_ms() {
                    Some("tool deadline elapsed before execution")
                } else {
                    None
                };
                if let Some(reason) = reason {
                    call_events.complete(self.events, AttachmentCallOutcome::Unavailable);
                    let mut retained = RetainedCall {
                        identity,
                        timing,
                        progress: Progress::Pending,
                    };
                    let receipt = match retained.finish(&unavailable(reason)) {
                        Ok(r) => r,
                        Err(e) => return Some(ConnectionEnd::Failed(e)),
                    };
                    self.journal.insert(call_id.clone().into(), retained);
                    if let Err(e) = send_retained(
                        &mut self.socket,
                        &self.journal[call_id.as_str()],
                        &receipt,
                        false,
                    )
                    .await
                    {
                        return Some(ConnectionEnd::Failed(e));
                    }
                    return None;
                }
                let task = self.spawn_call(
                    identity.clone(),
                    Arc::clone(&timing),
                    tool_timeout,
                    call_events,
                );
                self.journal.insert(
                    call_id.into(),
                    RetainedCall {
                        identity,
                        timing,
                        progress: Progress::Running(task),
                    },
                );
            }
            EndpointFrame::TurnEnded {
                session_id,
                turn_id,
                hook_event_name,
            } => {
                if nanocode_platform::timeout(
                    Duration::from_secs(5),
                    self.runtime
                        .end_turn(&session_id, &turn_id, &hook_event_name),
                )
                .await
                .is_err()
                {
                    warn!(target: T, "turn cleanup timed out; not retried");
                }
            }
            EndpointFrame::Cancel { call_id } => {
                let (pc, pr) = pending_counts(self.journal);
                info!(target: T, stage = "attachment.call.cancel_received", transport_call_id = call_id.as_str(), pending_calls = pc, pending_receipts = pr, reason_code = "cancel_received", "attachment cancellation received");
                if let Some(call) = self.journal.get_mut(call_id.as_str()) {
                    let replayed = call.receipt().is_some();
                    if call.timing.read(|c| c.result_queued.is_some()) {
                        return None;
                    }
                    if let Some(task) = call.take_task() {
                        task.abort();
                        if let Some(idx) = self.active.iter().position(|t| t.id() == task.id()) {
                            let _ = self.active.swap_remove(idx).await;
                        }
                        if call.timing.read(|c| c.result_queued.is_some()) {
                            return None;
                        }
                        if let Err(e) =
                            call.finish(&ambiguous("tool execution was cancelled after dispatch"))
                        {
                            return Some(ConnectionEnd::Failed(e));
                        }
                    }
                    if let Some(r) = call.receipt()
                        && let Err(e) = send_retained(&mut self.socket, call, r, replayed).await
                    {
                        return Some(ConnectionEnd::Failed(e));
                    }
                }
            }
            EndpointFrame::Ack { call_id } => {
                let (pc, pr) = pending_counts(self.journal);
                info!(target: T, stage = "attachment.result_ack_received", transport_call_id = call_id.as_str(), pending_calls = pc, pending_receipts = pr, "attachment receipt acknowledgement received");
                if self
                    .journal
                    .get(call_id.as_str())
                    .is_some_and(|c| c.receipt().is_some())
                {
                    self.journal.remove(call_id.as_str());
                }
            }
            EndpointFrame::Recover { call_ids } => {
                for id in call_ids {
                    let sent = match self.journal.get(id.as_str()) {
                        Some(c) => match c.receipt() {
                            Some(r) => send_retained(&mut self.socket, c, r, true).await,
                            None => {
                                send_frame(
                                    &mut self.socket,
                                    &RunnerFrame::Status {
                                        call_id: id.as_str().into(),
                                        state: CommandStatus::Running,
                                    },
                                    true,
                                )
                                .await
                            }
                        },
                        None => {
                            send_frame(
                                &mut self.socket,
                                &RunnerFrame::Status {
                                    call_id: id.as_str().into(),
                                    state: CommandStatus::Missing,
                                },
                                true,
                            )
                            .await
                        }
                    };
                    if let Err(e) = sent {
                        return Some(ConnectionEnd::Failed(e));
                    }
                }
            }
            EndpointFrame::Draining {} => {
                if *drain != Drain::Requested {
                    return Some(ConnectionEnd::Rejected(
                        "unexpected draining acknowledgement".into(),
                    ));
                }
                let (pc, pr) = pending_counts(self.journal);
                info!(target: T, stage = "attachment.draining", pending_calls = pc, pending_receipts = pr, "attachment drain barrier acknowledged");
                *drain = Drain::Acknowledged;
            }
            EndpointFrame::Ready {} => {
                return Some(ConnectionEnd::Rejected("unexpected ready".into()));
            }
        }
        None
    }
}

async fn next_handshake_frame<S: nanocode_io::AsyncRead + nanocode_io::AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    commands: &mut mpsc::Receiver<Command>,
) -> Result<EndpointFrame, ConnectionEnd> {
    nanocode_sync::select! {
        cmd = commands.recv() => match cmd { Some(Command::Detach) | None => Err(ConnectionEnd::Detached) },
        frame = nanocode_platform::timeout(HANDSHAKE_TIMEOUT, async {
            loop {
                let incoming = socket.next().await;
                if let Some(f) = incoming_frame(socket, incoming).await? { return Ok(f); }
            }
        }) => match frame {
            Ok(f) => f,
            Err(_) => {
                warn!(target: T, stage = "attachment.ready_timeout", reason_code = "ready_timeout", "attachment readiness timed out");
                Err(ConnectionEnd::Failed(transport_err("timed out waiting for attachment readiness")))
            }
        },
    }
}

async fn incoming_frame<S: nanocode_io::AsyncRead + nanocode_io::AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    incoming: Option<Result<Message, nanocode_websocket::Error>>,
) -> Result<Option<EndpointFrame>, ConnectionEnd> {
    if let Some(Ok(Message::Close(f))) = &incoming {
        info!(target: T, stage = "attachment.socket.close_received", close_code = f.as_ref().map(|f| u16::from(f.code)), reason_code = "remote_close", "attachment close received");
    }
    match incoming {
        Some(Ok(Message::Text(text))) => EndpointFrame::parse(&text)
            .map(Some)
            .map_err(|r| ConnectionEnd::Rejected(r.into())),
        Some(Ok(Message::Ping(p))) => {
            socket
                .send(Message::Pong(p))
                .await
                .map_err(|e| ConnectionEnd::Failed(transport_err(e)))?;
            Ok(None)
        }
        Some(Ok(Message::Pong(_))) => Ok(None),
        Some(Ok(Message::Close(Some(f)))) if f.code == CloseCode::Policy => {
            Err(ConnectionEnd::Rejected(if f.reason.is_empty() {
                "endpoint rejected the attachment".into()
            } else {
                f.reason.to_string().into()
            }))
        }
        Some(Ok(Message::Close(_))) | None => Err(ConnectionEnd::Disconnected),
        Some(Ok(_)) => Err(ConnectionEnd::Rejected(
            "endpoint sent a non-text frame".into(),
        )),
        Some(Err(e)) => Err(ConnectionEnd::Failed(transport_err(e))),
    }
}

async fn reject<S: nanocode_io::AsyncRead + nanocode_io::AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    reason: impl Into<Box<str>>,
) -> ConnectionEnd {
    let reason = reason.into();
    policy_close(socket, &reason).await;
    ConnectionEnd::Rejected(reason)
}

async fn policy_close<S: nanocode_io::AsyncRead + nanocode_io::AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    reason: &str,
) {
    warn!(target: T, stage = "attachment.socket.close_sent", close_code = u16::from(CloseCode::Policy), reason_code = "protocol_rejected", "attachment close sent");
    let r = bounded(reason);
    let r = r
        .get(..r.len().min(123))
        .unwrap_or("attachment protocol violation");
    let _ = socket
        .close(Some(CloseFrame {
            code: CloseCode::Policy,
            reason: r.into(),
        }))
        .await;
}

async fn send_diagnostics<S: nanocode_io::AsyncRead + nanocode_io::AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    call_id: &str,
    clock: &Arc<Atom<CallClock>>,
    prepared: bool,
) -> Result<(), AttachmentError> {
    let now = Instant::now();
    let phases = clock.update(|c| {
        let all = [
            (DiagnosticStage::Received, Some(c.received)),
            (DiagnosticStage::ExecutionStarted, c.execution_started),
            (DiagnosticStage::ExecutionFinished, c.execution_finished),
            (DiagnosticStage::ResultPrepared, prepared.then_some(now)),
        ];
        let mut pending = Vec::with_capacity(4);
        for (i, (stage, at)) in all.into_iter().enumerate() {
            if let Some(at) = at
                && c.diagnostics_sent & (1 << i) == 0
            {
                c.diagnostics_sent |= 1 << i;
                let elapsed_ms =
                    ms(at.saturating_duration_since(c.received)).min(9_007_199_254_740_991.0);
                pending.push((stage, elapsed_ms, c.span.clone()));
            }
        }
        pending
    });
    let count = phases.len();
    for (stage, elapsed_ms, span) in phases {
        if matches!(
            stage,
            DiagnosticStage::Received | DiagnosticStage::ResultPrepared
        ) {
            span.in_scope(
                || info!(target: T, stage = stage.name(), elapsed_ms, "attachment execution phase"),
            );
        }
        send_frame(
            socket,
            &RunnerFrame::Diagnostic {
                call_id: call_id.into(),
                stage,
                elapsed_ms,
            },
            false,
        )
        .await?;
    }
    if !prepared && count > 0 {
        socket.flush().await.map_err(transport_err)?;
    }
    Ok(())
}

async fn send_retained<S: nanocode_io::AsyncRead + nanocode_io::AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    call: &RetainedCall,
    receipt: &Utf8Bytes,
    replayed: bool,
) -> Result<(), AttachmentError> {
    let started = Instant::now();
    let received = call.timing.read(|c| c.received);
    let cid = call.identity.call_id.as_ref();
    info!(target: T, stage = "attachment.result_send_started", transport_call_id = cid, replayed, elapsed_ms = ms(started.duration_since(received)), "attachment terminal transmission started");
    send_diagnostics(socket, cid, &call.timing, true).await?;
    socket
        .feed(Message::Text(receipt.clone()))
        .await
        .map_err(transport_err)?;
    let flush_started = Instant::now();
    info!(target: T, stage = "attachment.result_flush_started", transport_call_id = cid, replayed, feed_ms = ms(flush_started.duration_since(started)), elapsed_ms = ms(flush_started.duration_since(received)), "attachment terminal flush started");
    socket.flush().await.map_err(transport_err)?;
    let flushed = Instant::now();
    info!(
        target: T, stage = if replayed { "attachment.result_replayed" } else { "attachment.result_sent" },
        transport_call_id = cid, feed_ms = ms(flush_started.duration_since(started)),
        flush_ms = ms(flushed.duration_since(flush_started)), send_ms = ms(flushed.duration_since(started)),
        elapsed_ms = ms(flushed.duration_since(received)), "attachment terminal receipt flushed"
    );
    Ok(())
}

fn encode_result(
    call_id: &str,
    outcome: &Value,
    clock: &Arc<Atom<CallClock>>,
) -> Result<String, AttachmentError> {
    let started = Instant::now();
    let mut timing = clock.read(|c| c.snapshot(started));
    let mut text = serde_json::to_string(&RunnerFrame::Result {
        call_id: call_id.into(),
        outcome: Cow::Borrowed(outcome),
        timing: None,
    })
    .map_err(transport_err)?;
    let enc = ms(started.elapsed());
    timing.result_encode_ms += enc;
    timing.host_elapsed_ms += enc;
    text.pop();
    text.push_str(",\"timing\":");
    text.push_str(&serde_json::to_string(&timing).map_err(transport_err)?);
    text.push('}');
    Ok(text)
}

async fn send_frame<
    S: nanocode_io::AsyncRead + nanocode_io::AsyncWrite + Unpin,
    F: serde::Serialize,
>(
    socket: &mut WebSocketStream<S>,
    frame: &F,
    flush: bool,
) -> Result<(), AttachmentError> {
    let msg = Message::Text(serde_json::to_string(frame).map_err(transport_err)?.into());
    if flush {
        socket.send(msg).await
    } else {
        socket.feed(msg).await
    }
    .map_err(transport_err)
}

fn unavailable(msg: &str) -> Value {
    json!({"status": "unavailable", "message": bounded(msg)})
}
fn ambiguous(msg: &str) -> Value {
    json!({"status": "ambiguous", "message": bounded(msg)})
}

fn bounded_completed_failure(msg: &str, byte_budget: u64) -> (Value, AttachmentCallOutcome) {
    let out = json!({"output": bounded(msg), "success": false, "structured_result": null, "metadata": null, "process_trace": null});
    if serde_json::to_vec(&out).is_ok_and(|b| b.len() as u64 <= byte_budget) {
        (
            json!({"status": "completed", "output": out}),
            AttachmentCallOutcome::Completed,
        )
    } else {
        (
            ambiguous("tool output exceeded byte budget"),
            AttachmentCallOutcome::Ambiguous,
        )
    }
}

fn bounded(msg: &str) -> &str {
    msg.get(..msg.len().min(2048)).unwrap_or("tool failed")
}

fn emit(events: &mpsc::Sender<AttachmentEvent>, event: AttachmentEvent) {
    match &event {
        AttachmentEvent::Connecting => {
            info!(target: T, stage = "attachment.connecting", "connecting attachment")
        }
        AttachmentEvent::Retrying { reason, delay_ms } => {
            info!(target: T, reason = reason.as_ref(), delay_ms, "retrying attachment")
        }
        AttachmentEvent::Attached => {
            info!(target: T, stage = "attachment.attached", "attachment accepted")
        }
        AttachmentEvent::CatalogPublished { tool_count } => {
            info!(target: T, stage = "attachment.catalog_published", tool.count = tool_count, "attachment catalog published")
        }
        AttachmentEvent::Detached { .. } => {
            info!(target: T, stage = "attachment.detached", "attachment detached")
        }
        AttachmentEvent::Fenced { .. } => {
            warn!(target: T, stage = "attachment.fenced", "attachment fenced")
        }
        AttachmentEvent::CallStarted { .. } | AttachmentEvent::CallCompleted { .. } => {}
    }
    let _ = events.try_send(event);
}

async fn accept_runner(
    listener: &TcpListener,
    authorization: &str,
    events: &mpsc::Sender<AttachmentEvent>,
) -> Result<
    (
        WebSocketStream<MaybeTlsStream<TcpStream>>,
        Response<Option<Vec<u8>>>,
    ),
    nanocode_websocket::Error,
> {
    loop {
        let (stream, _) = listener.accept().await?;
        stream.set_nodelay(true)?;
        let auth = |req: &server::Request, mut res: server::Response| {
            let (bearer, protocol) = extract_bearer_auth(req.headers());
            let expected = authorization.strip_prefix("Bearer ");
            if req
                .headers()
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                == Some(authorization)
                || protocol.is_some() && protocol == expected
                || bearer.is_some() && bearer == expected
            {
                if protocol.is_some() {
                    res.headers_mut().insert(
                        header::SEC_WEBSOCKET_PROTOCOL,
                        HeaderValue::from_static("bearer"),
                    );
                }
                Ok(res)
            } else {
                emit(
                    events,
                    AttachmentEvent::Retrying {
                        reason: "authentication_failed".into(),
                        delay_ms: 0,
                    },
                );
                let mut rej = server::ErrorResponse::new(Some("invalid runner credential".into()));
                *rej.status_mut() = StatusCode::UNAUTHORIZED;
                Err(rej)
            }
        };
        if let Ok(Ok(socket)) = nanocode_platform::timeout(
            HANDSHAKE_TIMEOUT,
            nanocode_websocket::accept_hdr_async(MaybeTlsStream::Plain(stream), auth),
        )
        .await
        {
            return Ok((socket, Response::new(None)));
        }
    }
}
