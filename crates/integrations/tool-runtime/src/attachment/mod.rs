mod driver;
mod host;
#[cfg(not(target_family = "wasm"))]
mod pool;
mod protocol;
pub(crate) mod routing;

pub(crate) use driver::{INITIAL_TRANSPORT_BACKOFF, MAX_TRANSPORT_BACKOFF};
pub use host::{RemoteRunner, RemoteTool, RemoteTools, RunnerConnection, RunnerHost};
pub use nanocode_tool_host::attachment::{
    AttachmentCallOutcome, AttachmentError, ProcessRouteStore, RemoteMode, RunnerRouting,
};
#[cfg(not(target_family = "wasm"))]
pub use pool::{
    Runner, RunnerEvent, RunnerHandle, RunnerInfo, RunnerPool, RunnerProtocol, RunnerServer,
    RunnerServerConfig, RunnerSpec, RunnerStatus, Started,
};
pub(crate) use protocol::HEARTBEAT_INTERVAL;
pub use protocol::{
    AttachmentCall, CommandStatus, DiagnosticStage, EndpointFrame, ReceiptTiming, RunnerFrame,
};

use std::{
    collections::HashSet,
    fmt,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use nanocode_http::types::{HeaderMap, HeaderValue, Request, header};
use nanocode_sync::{Stream, future, mpsc, watch};
use nanocode_tls::install_default_rustls_crypto_provider;
use nanocode_url::{Host, Url};
use nanocode_websocket::{IntoClientRequest, Message, WebSocketStream};

use crate::{
    Tools,
    prepared::{PreparedToolError, PreparedToolRuntime, PreparedTools},
};

pub(crate) const PATCH_PREFIXES: [&str; 4] = [
    "*** Add File: ",
    "*** Update File: ",
    "*** Delete File: ",
    "*** Move to: ",
];

const MAX_ATTACHMENT_ID_BYTES: usize = 123;
const MAX_MACHINE_NAME_BYTES: usize = 128;
const MAX_MACHINE_WORKSPACE_BYTES: usize = 1024;
const MAX_MACHINE_CAPABILITIES: usize = 64;
const MAX_MACHINE_CAPABILITY_BYTES: usize = 64;

pub(crate) fn reconnect_delay(backoff: &mut Duration) -> Duration {
    driver::Failure::Transport.delay(backoff, None)
}

pub(super) fn transport_err(e: impl fmt::Display) -> AttachmentError {
    AttachmentError::Transport(e.to_string().into())
}

pub(super) fn catalog_err(e: impl fmt::Display) -> AttachmentError {
    AttachmentError::Catalog(e.to_string().into())
}

pub(super) fn websocket_upgrade_error(failure: impl fmt::Display) -> AttachmentError {
    AttachmentError::Transport(format!("runner WebSocket upgrade: {failure}").into())
}

pub(super) fn dial_upgrade_error(failure: nanocode_websocket::Error) -> AttachmentError {
    match &failure {
        nanocode_websocket::Error::Http(r) if matches!(r.status().as_u16(), 401 | 403) => {
            AttachmentError::Authentication(
                format!("runner rejected the bearer credential: {failure}").into(),
            )
        }
        _ => websocket_upgrade_error(failure),
    }
}

pub(super) fn catalog_wait_error(failure: impl fmt::Display) -> AttachmentError {
    AttachmentError::Transport(format!("waiting for runner catalog: {failure}").into())
}

pub(super) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

pub(crate) fn extract_bearer_auth(headers: &HeaderMap) -> (Option<&str>, Option<&str>) {
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let protocol = headers
        .get(header::SEC_WEBSOCKET_PROTOCOL)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            let mut vals = v.split(',').map(str::trim);
            (vals.next() == Some("bearer"))
                .then(|| vals.next())
                .flatten()
        });
    (bearer, protocol)
}

pub(super) fn build_ws_request(
    endpoint: &str,
    bearer: &str,
    zstd: bool,
) -> Result<Request<()>, AttachmentError> {
    let mut req = endpoint
        .into_client_request()
        .map_err(websocket_upgrade_error)?;
    let mut auth = HeaderValue::from_str(&format!("Bearer {bearer}"))
        .map_err(|e| transport_err(format!("encoding runner bearer credential: {e}")))?;
    auth.set_sensitive(true);
    req.headers_mut().insert(header::AUTHORIZATION, auth);
    if zstd {
        req.headers_mut().insert(
            crate::remote::WIRE_HEADER,
            HeaderValue::from_static(crate::remote::WIRE_ZSTD_STREAM),
        );
    }
    Ok(req)
}

pub(super) struct TextFrames<S>(pub WebSocketStream<S>);

impl<S: nanocode_io::AsyncRead + nanocode_io::AsyncWrite + Unpin> Stream for TextFrames<S> {
    type Item = Result<String, nanocode_websocket::Error>;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        loop {
            match std::pin::Pin::new(&mut self.0).poll_next(cx) {
                std::task::Poll::Ready(Some(Ok(Message::Text(t)))) => {
                    return std::task::Poll::Ready(Some(Ok(t.to_string())));
                }
                std::task::Poll::Ready(Some(Ok(Message::Binary(_)))) => {
                    return std::task::Poll::Ready(Some(Err(nanocode_websocket::Error::Io(
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "runner sent a binary frame",
                        ),
                    ))));
                }
                std::task::Poll::Ready(Some(Ok(_))) => continue,
                std::task::Poll::Ready(Some(Err(e))) => {
                    return std::task::Poll::Ready(Some(Err(e)));
                }
                std::task::Poll::Ready(None) => return std::task::Poll::Ready(None),
                std::task::Poll::Pending => return std::task::Poll::Pending,
            }
        }
    }
}

impl<S: nanocode_io::AsyncRead + nanocode_io::AsyncWrite + Unpin> nanocode_sync::Sink<String>
    for TextFrames<S>
{
    type Error = nanocode_websocket::Error;
    fn poll_ready(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::pin::Pin::new(&mut self.0).poll_ready(cx)
    }
    fn start_send(mut self: std::pin::Pin<&mut Self>, item: String) -> Result<(), Self::Error> {
        std::pin::Pin::new(&mut self.0).start_send(Message::text(item))
    }
    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::pin::Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_close(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::pin::Pin::new(&mut self.0).poll_close(cx)
    }
}

pub(super) fn valid_safe_identifier(value: &str, max_bytes: usize) -> bool {
    value.len() <= max_bytes
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "MachineWire")]
pub struct AttachmentMachine {
    id: Box<str>,
    name: Box<str>,
    workspace: Box<str>,
    capabilities: Box<[Box<str>]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resources: Option<AttachmentResourceObservation>,
}

impl AttachmentMachine {
    pub fn new<I, S>(
        id: impl Into<String>,
        name: impl Into<String>,
        workspace: impl Into<String>,
        capabilities: I,
    ) -> Result<Self, AttachmentError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let id = id.into();
        if !valid_safe_identifier(&id, MAX_ATTACHMENT_ID_BYTES) {
            return Err(catalog_err(
                "attachment machine id must be a safe ASCII identifier of at most 123 bytes",
            ));
        }
        let name = name.into();
        let name = name.trim();
        if name.is_empty() || name.len() > MAX_MACHINE_NAME_BYTES {
            return Err(catalog_err(
                "attachment machine name must be 1-128 UTF-8 bytes",
            ));
        }
        let workspace = workspace.into();
        if workspace.trim().is_empty()
            || workspace.len() > MAX_MACHINE_WORKSPACE_BYTES
            || workspace.contains('\0')
        {
            return Err(catalog_err(
                "attachment machine workspace must be 1-1024 UTF-8 bytes without NUL",
            ));
        }
        let caps: Vec<String> = capabilities.into_iter().map(Into::into).collect();
        if caps.len() > MAX_MACHINE_CAPABILITIES {
            return Err(catalog_err(
                "attachment machines support at most 64 capabilities",
            ));
        }
        let mut unique = HashSet::with_capacity(caps.len());
        let cap_ok = |v: &str| {
            v.len() <= MAX_MACHINE_CAPABILITY_BYTES
                && v.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                && v.bytes().all(|b| {
                    b.is_ascii_lowercase()
                        || b.is_ascii_digit()
                        || matches!(b, b'.' | b'_' | b':' | b'-')
                })
        };
        if caps
            .iter()
            .any(|c| !cap_ok(c) || !unique.insert(c.as_str()))
        {
            return Err(catalog_err(
                "attachment machine capabilities must be unique safe ASCII identifiers",
            ));
        }
        Ok(Self {
            id: id.into(),
            name: name.into(),
            workspace: workspace.into(),
            resources: None,
            capabilities: caps.into_iter().map(String::into_boxed_str).collect(),
        })
    }

    #[must_use]
    pub const fn resources(&self) -> Option<&AttachmentResourceObservation> {
        self.resources.as_ref()
    }
    #[must_use]
    pub const fn with_resources(mut self, resources: AttachmentResourceObservation) -> Self {
        self.resources = Some(resources);
        self
    }
    #[must_use]
    pub const fn id(&self) -> &str {
        &self.id
    }
    #[must_use]
    pub const fn name(&self) -> &str {
        &self.name
    }
    #[must_use]
    pub const fn workspace(&self) -> &str {
        &self.workspace
    }
    #[must_use]
    pub const fn capabilities(&self) -> &[Box<str>] {
        &self.capabilities
    }
}

#[derive(serde::Deserialize)]
struct MachineWire {
    id: String,
    name: String,
    workspace: String,
    capabilities: Vec<String>,
    #[serde(default)]
    resources: Option<AttachmentResourceObservation>,
}

impl TryFrom<MachineWire> for AttachmentMachine {
    type Error = AttachmentError;
    fn try_from(w: MachineWire) -> Result<Self, Self::Error> {
        let m = Self::new(w.id, w.name, w.workspace, w.capabilities)?;
        Ok(w.resources.map_or(m.clone(), |r| m.with_resources(r)))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AttachmentResourceObservation {
    pub observed_at_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_logical_count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_available_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_available_bytes: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AttachmentMetadata {
    attachment_id: Box<str>,
    machine: Option<AttachmentMachine>,
}

impl AttachmentMetadata {
    pub fn named(attachment_id: impl Into<String>) -> Result<Self, AttachmentError> {
        let id = attachment_id.into();
        if !valid_safe_identifier(&id, MAX_ATTACHMENT_ID_BYTES) {
            return Err(catalog_err(
                "attachment id must be a safe ASCII identifier of at most 123 bytes",
            ));
        }
        Ok(Self {
            attachment_id: id.into(),
            machine: None,
        })
    }
    #[must_use]
    pub fn machine(machine: AttachmentMachine) -> Self {
        Self {
            attachment_id: machine.id.clone(),
            machine: Some(machine),
        }
    }
    #[must_use]
    pub const fn attachment_id(&self) -> &str {
        &self.attachment_id
    }
    #[must_use]
    pub const fn attached_machine(&self) -> Option<&AttachmentMachine> {
        self.machine.as_ref()
    }
}

#[derive(Clone, Eq, PartialEq)]
pub struct AttachmentTarget {
    endpoint: Url,
    bearer: Arc<str>,
}

impl AttachmentTarget {
    pub fn new(
        endpoint: impl AsRef<str>,
        bearer: impl Into<String>,
    ) -> Result<Self, AttachmentError> {
        let endpoint = Url::parse(endpoint.as_ref()).map_err(transport_err)?;
        if !matches!(endpoint.scheme(), "ws" | "wss")
            || endpoint.host_str().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(transport_err(
                "attachment target must be a final ws/wss URL without credentials or a fragment",
            ));
        }
        let loopback = match endpoint.host() {
            Some(Host::Ipv4(a)) => a.is_loopback(),
            Some(Host::Ipv6(a)) => a.is_loopback(),
            Some(Host::Domain(n)) => n.eq_ignore_ascii_case("localhost"),
            None => false,
        };
        if endpoint.scheme() == "ws" && !loopback {
            return Err(transport_err(
                "plaintext attachment targets require a literal loopback host; use wss otherwise",
            ));
        }
        let bearer = bearer.into();
        if bearer.trim().is_empty() {
            return Err(AttachmentError::Authentication(
                "bearer credential must not be empty".into(),
            ));
        }
        Ok(Self {
            endpoint,
            bearer: bearer.into(),
        })
    }
    #[must_use]
    pub const fn endpoint(&self) -> &Url {
        &self.endpoint
    }
    #[must_use]
    pub fn bearer(&self) -> &str {
        &self.bearer
    }
}

impl fmt::Debug for AttachmentTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AttachmentTarget")
            .field("endpoint", &self.endpoint)
            .field("bearer", &"[REDACTED]")
            .finish()
    }
}

pub struct AttachmentConnector {
    tools: Tools,
    target: AttachmentTarget,
    metadata: Option<AttachmentMetadata>,
}

impl nanocode_tool_host::AttachTarget for AttachmentTarget {
    type Connector = AttachmentConnector;
    fn connect_tools(self, tools: Tools) -> AttachmentConnector {
        AttachmentConnector {
            tools,
            target: self,
            metadata: None,
        }
    }
}

impl AttachmentConnector {
    #[must_use]
    pub fn metadata(mut self, metadata: AttachmentMetadata) -> Self {
        self.metadata = Some(metadata);
        self
    }

    pub fn start(self) -> Result<(Attachment, AttachmentEvents), AttachmentError> {
        install_default_rustls_crypto_provider();
        let prepared = PreparedTools::prepare(&self.tools)?;
        let (command_tx, command_rx) = mpsc::channel(8);
        let (event_tx, event_rx) = mpsc::channel(128);
        let (status_tx, status_rx) = watch::channel(AttachmentStatus::Connecting);
        let (closed_tx, closed_rx) = watch::channel(None);
        let refs = Arc::new(HandleRefs { command_tx });
        nanocode_platform::spawn_task(initialize_and_run(
            prepared,
            self.target,
            self.metadata,
            command_rx,
            event_tx,
            status_tx,
            closed_tx,
        ));
        Ok((
            Attachment {
                refs,
                status: status_rx,
                closed: closed_rx,
            },
            AttachmentEvents { events: event_rx },
        ))
    }

    pub fn connect(
        self,
    ) -> future::BoxFuture<'static, Result<(Attachment, AttachmentEvents), AttachmentError>> {
        Box::pin(async move {
            let (attachment, events) = self.start()?;
            attachment.wait_until_ready().await?;
            Ok((attachment, events))
        })
    }
}

async fn initialize_and_run(
    prepared: PreparedTools,
    target: AttachmentTarget,
    metadata: Option<AttachmentMetadata>,
    mut command_rx: mpsc::Receiver<driver::Command>,
    event_tx: mpsc::Sender<AttachmentEvent>,
    status_tx: watch::Sender<AttachmentStatus>,
    closed_tx: watch::Sender<Option<Result<(), AttachmentError>>>,
) {
    let prepare_started = std::time::Instant::now();
    let runtime = nanocode_sync::select! {
        cmd = command_rx.recv() => {
            debug_assert!(matches!(cmd, Some(driver::Command::Detach) | None));
            let _ = status_tx.send(AttachmentStatus::Disconnected);
            let _ = closed_tx.send(Some(Ok(())));
            return;
        }
        init = PreparedToolRuntime::initialize(prepared) => match init {
            Ok(rt) => Arc::new(rt),
            Err(e) => {
                let _ = status_tx.send(AttachmentStatus::Disconnected);
                let _ = closed_tx.send(Some(Err(e.into())));
                return;
            }
        },
    };
    let build = || -> Result<driver::Config, AttachmentError> {
        let tools = runtime.catalog()?;
        let names = tools
            .as_array()
            .and_then(|entries| {
                entries
                    .iter()
                    .map(|e| {
                        e.pointer("/definition/name")
                            .and_then(serde_json::Value::as_str)
                    })
                    .collect::<Option<Vec<_>>>()
            })
            .ok_or_else(|| catalog_err("catalog tool name is missing"))?;
        crate::host::validate_public_tool_catalog_names(names).map_err(catalog_err)?;
        Ok(driver::Config {
            endpoint: target.endpoint,
            listener: None,
            authorization: format!("Bearer {}", target.bearer).into(),
            tools,
            metadata,
        })
    };
    let config = match build() {
        Ok(cfg) => cfg,
        Err(e) => {
            let _ = status_tx.send(AttachmentStatus::Disconnected);
            runtime.shutdown().await;
            let _ = closed_tx.send(Some(Err(e)));
            return;
        }
    };
    nanocode_trace::info!(
        target: "nanocode_code_mode::attachment",
        stage = "attachment.catalog_prepared",
        duration_ms = prepare_started.elapsed().as_secs_f64() * 1000.0,
        "attachment catalog prepared"
    );
    driver::run(config, runtime, command_rx, event_tx, status_tx, closed_tx).await;
}

struct HandleRefs {
    command_tx: mpsc::Sender<driver::Command>,
}
impl Drop for HandleRefs {
    fn drop(&mut self) {
        let _ = self.command_tx.try_send(driver::Command::Detach);
    }
}

#[derive(Clone)]
pub struct Attachment {
    refs: Arc<HandleRefs>,
    status: watch::Receiver<AttachmentStatus>,
    closed: watch::Receiver<Option<Result<(), AttachmentError>>>,
}

impl fmt::Debug for Attachment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Attachment")
            .field("status", &self.status())
            .finish_non_exhaustive()
    }
}

impl Attachment {
    #[must_use]
    pub fn status(&self) -> AttachmentStatus {
        self.status.borrow().clone()
    }
    pub fn detach(self) -> future::BoxFuture<'static, Result<(), AttachmentError>> {
        Box::pin(async move {
            let _ = self.refs.command_tx.try_send(driver::Command::Detach);
            self.closed().await
        })
    }
    pub fn closed<'call>(&'call self) -> future::BoxFuture<'call, Result<(), AttachmentError>> {
        Box::pin(async move {
            let mut closed = self.closed.clone();
            loop {
                if let Some(res) = closed.borrow().clone() {
                    return res;
                }
                if closed.changed().await.is_err() {
                    return closed
                        .borrow()
                        .clone()
                        .unwrap_or(Err(AttachmentError::Closed));
                }
            }
        })
    }
    async fn wait_until_ready(&self) -> Result<(), AttachmentError> {
        let mut status = self.status.clone();
        loop {
            match status.borrow().clone() {
                AttachmentStatus::Ready => return Ok(()),
                AttachmentStatus::Fenced => return self.closed().await,
                _ => {}
            }
            nanocode_sync::select! {
                changed = status.changed() => if changed.is_err() { return self.closed().await },
                res = self.closed() => return res,
            }
        }
    }
}

pub struct AttachmentEvents {
    events: mpsc::Receiver<AttachmentEvent>,
}
impl fmt::Debug for AttachmentEvents {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AttachmentEvents").finish_non_exhaustive()
    }
}
impl AttachmentEvents {
    pub fn recv<'call>(&'call mut self) -> future::BoxFuture<'call, Option<AttachmentEvent>> {
        Box::pin(async move { self.events.recv().await })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum AttachmentStatus {
    Connecting,
    Ready,
    Disconnected,
    Fenced,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum AttachmentEvent {
    Connecting,
    Retrying {
        reason: Box<str>,
        delay_ms: u64,
    },
    Attached,
    CatalogPublished {
        tool_count: usize,
    },
    CallStarted {
        call_id: Box<str>,
        name: Box<str>,
    },
    CallCompleted {
        call_id: Box<str>,
        outcome: AttachmentCallOutcome,
    },
    Detached {
        reason: Box<str>,
    },
    Fenced {
        reason: Box<str>,
    },
}

impl From<PreparedToolError> for AttachmentError {
    fn from(error: PreparedToolError) -> Self {
        catalog_err(error)
    }
}

pub enum RunnerEndpoint {
    Listen(std::net::SocketAddr),
    Connect(String),
}

pub struct RunnerConfig {
    pub endpoint: RunnerEndpoint,
    pub token: String,
    pub workspace: PathBuf,
    pub name: String,
}

pub fn run_runner(
    config: RunnerConfig,
    tools: Tools,
) -> future::BoxFuture<'static, Result<(), AttachmentError>> {
    run_runner_with_tools(config, tools)
}

pub fn run_runner_with_tools(
    config: RunnerConfig,
    tools: Tools,
) -> future::BoxFuture<'static, Result<(), AttachmentError>> {
    Box::pin(async move {
        RemoteRunner::new(config.name.clone())?;
        let ws = nanocode_executor::fs::canonicalize(&config.workspace)
            .await
            .map_err(transport_err)?;
        let metadata = AttachmentMetadata::machine(AttachmentMachine::new(
            config.name.clone(),
            config.name,
            ws.to_string_lossy(),
            ["process", "files"],
        )?);
        match config.endpoint {
            RunnerEndpoint::Connect(endpoint) => {
                let (attachment, mut events) = tools
                    .attach(AttachmentTarget::new(endpoint, config.token)?)
                    .metadata(metadata)
                    .start()?;
                nanocode_sync::select! {
                    res = attachment.closed() => res,
                    _ = async { while let Some(ev) = events.recv().await { log_runner_event(&ev); } } => attachment.closed().await,
                    sig = nanocode_executor::signal::ctrl_c() => { sig.map_err(transport_err)?; attachment.detach().await }
                }
            }
            RunnerEndpoint::Listen(address) => {
                if !address.ip().is_loopback() {
                    return Err(transport_err(
                        "plaintext runner listeners require a loopback address; use a TLS proxy for remote access",
                    ));
                }
                let target = AttachmentTarget::new(format!("ws://{address}/"), config.token)?;
                let listener = nanocode_executor::TcpListener::bind(address)
                    .await
                    .map_err(transport_err)?;
                let rt = Arc::new(
                    PreparedToolRuntime::initialize(PreparedTools::prepare(&tools)?).await?,
                );
                let catalog = rt.catalog()?;
                let (cmds, cmd_rx) = mpsc::channel(1);
                let (ev_tx, mut ev_rx) = mpsc::channel(128);
                let (status, _) = watch::channel(AttachmentStatus::Connecting);
                let (closed, closed_rx) = watch::channel(None);
                let mut running = Box::pin(driver::run(
                    driver::Config {
                        endpoint: target.endpoint().clone(),
                        listener: Some(listener),
                        authorization: format!("Bearer {}", target.bearer()).into(),
                        tools: catalog,
                        metadata: Some(metadata),
                    },
                    rt,
                    cmd_rx,
                    ev_tx,
                    status,
                    closed,
                ));
                nanocode_sync::select! {
                    _ = &mut running => {}
                    _ = async { while let Some(ev) = ev_rx.recv().await { log_runner_event(&ev); } } => {}
                    sig = nanocode_executor::signal::ctrl_c() => {
                        sig.map_err(transport_err)?;
                        let _ = cmds.send(driver::Command::Detach).await;
                        running.await;
                    }
                }
                closed_rx
                    .borrow()
                    .clone()
                    .unwrap_or(Err(AttachmentError::Closed))
            }
        }
    })
}

fn log_runner_event(event: &AttachmentEvent) {
    match event {
        AttachmentEvent::Connecting => eprintln!("runner: connecting"),
        AttachmentEvent::Retrying { reason, delay_ms } => {
            eprintln!("runner: retrying in {delay_ms}ms ({reason})")
        }
        AttachmentEvent::Attached => eprintln!("runner: connected"),
        AttachmentEvent::CatalogPublished { tool_count } => {
            eprintln!("runner: published {tool_count} tools")
        }
        AttachmentEvent::CallStarted { call_id, name } => {
            eprintln!("runner: executing {name} ({call_id})")
        }
        AttachmentEvent::CallCompleted { call_id, outcome } => {
            eprintln!("runner: completed {call_id} ({outcome:?})")
        }
        AttachmentEvent::Detached { reason } => eprintln!("runner: disconnected ({reason})"),
        AttachmentEvent::Fenced { reason } => eprintln!("runner: rejected ({reason})"),
    }
}
