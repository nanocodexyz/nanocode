use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering},
    },
    time::Duration,
};

use nanocode_executor::{TcpListener, TcpStream};
use nanocode_http::types::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use nanocode_io::{AsyncRead, AsyncWrite};
use nanocode_sync::{
    Atom, Signal, Sink, SinkExt, Slot, Stream, StreamExt, future::BoxFuture, mpsc, watch,
};
use nanocode_websocket::{
    CloseCode, CloseFrame, IntoClientRequest, MaybeTlsStream, Message, WebSocketConfig,
    WebSocketStream, server,
};
use serde_json::Value;

use super::{
    RemoteFrame as Frame,
    pricing::{Meter, Screened},
    *,
};
use crate::{
    ToolOutput,
    contract::{RunningTask, ToolOutputBody, ToolOutputContent},
    embedded::{HandCalls, JobNotices, OwnedToolContext},
    runtime::ToolRuntime,
};

const READ_BUFFER_BYTES: usize = 128 * 1024;
const LEAVE_CLOSE: Duration = Duration::from_secs(2);
const REFUSED_CREDENTIAL: &str = "invalid runner credential";
const UNRESPONSIVE: &str =
    "remote peer did not answer a WebSocket heartbeat ping within half of request_timeout";

#[derive(Clone, Copy)]
pub struct SocketPolicy {
    pub max_frame_bytes: usize,
    pub request_timeout: Duration,
}

impl SocketPolicy {
    #[must_use]
    pub fn runner() -> Self {
        Self {
            max_frame_bytes: WebSocketConfig::default().message_bytes_max,
            request_timeout: crate::attachment::HEARTBEAT_INTERVAL * 2,
        }
    }
}

#[derive(Clone)]
pub(crate) struct SocketShutdown {
    token: Arc<Signal>,
    reason: Arc<Atom<Option<&'static str>>>,
}

impl SocketShutdown {
    pub(crate) fn close(&self) {
        self.token.fire();
    }
    pub(crate) fn reject(&self, reason: &'static str) {
        self.reason.set(Some(reason));
        self.token.fire();
    }
    pub(crate) fn revoke(&self) {
        self.reject(nanocode_tool_host::attachment::ATTACHMENT_REVOKED_REASON);
    }
}

struct FireOnDrop(Arc<Signal>);
impl Drop for FireOnDrop {
    fn drop(&mut self) {
        self.0.fire();
    }
}

pub struct SocketTransport {
    client: RemoteClient,
    closed: Arc<watch::Sender<Option<String>>>,
    catalog: RemoteCatalog,
    shutdown: SocketShutdown,
    _shutdown: FireOnDrop,
}

#[must_use]
pub fn local_environment() -> HandEnvironment {
    let platform = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    HandEnvironment {
        platform: Some(platform.to_owned()),
        os_version: nanocode_home::shell::os_version()
            .filter(|v| !v.is_empty())
            .map(str::to_owned),
        shell: std::env::var_os("SHELL")
            .map(PathBuf::from)
            .and_then(|s| s.file_name().map(|n| n.to_string_lossy().into_owned()))
            .or_else(|| Some(nanocode_home::shell::default_shell_name().to_owned())),
        git_repository: None,
        git_status: None,
    }
}

#[must_use]
pub fn local_host_info() -> HandHostInfo {
    HandHostInfo {
        os_name: Some(std::env::consts::OS.to_owned()),
        kernel: nanocode_home::shell::os_version()
            .filter(|v| !v.is_empty())
            .map(str::to_owned),
        architecture: Some(std::env::consts::ARCH.to_owned()),
        cpu_cores: std::thread::available_parallelism()
            .ok()
            .and_then(|c| u32::try_from(c.get()).ok()),
        ..HandHostInfo::default()
    }
}

pub(super) fn error(value: impl std::fmt::Display) -> CodeModeHostError {
    CodeModeHostError::new(value.to_string())
}

pub(super) fn validate_policy(policy: SocketPolicy) -> Result<(), CodeModeHostError> {
    if policy.max_frame_bytes == 0 || policy.request_timeout.is_zero() {
        return Err(error(
            "max_frame_bytes and request_timeout must be positive",
        ));
    }
    if nanocode_platform::now()
        .checked_add(policy.request_timeout)
        .is_none()
    {
        return Err(error("request_timeout exceeds the clock range"));
    }
    if (policy.request_timeout / 2).is_zero() {
        return Err(error(
            "request_timeout must be at least 2ns so the heartbeat can ping every half request_timeout",
        ));
    }
    Ok(())
}

struct Liveness {
    origin: nanocode_platform::Instant,
    last_inbound_us: AtomicU64,
    probe_us: AtomicU64,
    heard: Signal,
    close_code: AtomicU16,
}

impl Liveness {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            origin: nanocode_platform::now(),
            last_inbound_us: AtomicU64::new(0),
            probe_us: AtomicU64::new(0),
            heard: Signal::new(),
            close_code: AtomicU16::new(0),
        })
    }
    fn close_code(&self) -> Option<u16> {
        Some(self.close_code.load(Ordering::Relaxed)).filter(|c| *c != 0)
    }
    fn elapsed_us(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_micros()).unwrap_or(u64::MAX)
    }
    fn touch(&self) {
        self.last_inbound_us
            .store(self.elapsed_us(), Ordering::Relaxed);
    }
    fn probe_sent(&self, started_us: u64) {
        if self.probe_us.load(Ordering::Relaxed) <= self.last_inbound_us.load(Ordering::Relaxed) {
            self.probe_us.store(started_us, Ordering::Relaxed);
        }
    }
    async fn watch(&self, window: Duration) {
        loop {
            let probe = self.probe_us.load(Ordering::Relaxed);
            if probe > self.last_inbound_us.load(Ordering::Relaxed) {
                let age = Duration::from_micros(self.elapsed_us().saturating_sub(probe));
                if age >= window {
                    return;
                }
                nanocode_platform::sleep(window - age).await;
            } else {
                nanocode_platform::sleep(window).await;
            }
        }
    }
}

fn ws_config(policy: SocketPolicy) -> WebSocketConfig {
    WebSocketConfig::default()
        .read_buffer_bytes(READ_BUFFER_BYTES)
        .message_bytes_max(policy.max_frame_bytes)
        .frame_bytes_max(policy.max_frame_bytes)
}

pub(super) type DialedSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub(super) enum Dial {
    Rejected(CodeModeHostError, Option<u16>),
    Failed(CodeModeHostError),
}

async fn connect(
    target: crate::attachment::AttachmentTarget,
    policy: SocketPolicy,
) -> Result<(DialedSocket, bool), CodeModeHostError> {
    dial_staged(&target, &HeaderMap::new(), policy)
        .await
        .map(|(s, _, _, zstd)| (s, zstd))
        .map_err(|f| match f {
            Dial::Rejected(e, _) | Dial::Failed(e) => e,
        })
}

pub(super) fn request_headers(pairs: &[(String, String)]) -> Result<HeaderMap, CodeModeHostError> {
    let mut headers = HeaderMap::new();
    for (name, value) in pairs {
        let h = HeaderName::from_bytes(name.as_bytes())
            .map_err(|e| error(format!("invalid hand header name {name:?}: {e}")))?;
        if [
            header::AUTHORIZATION,
            header::CONNECTION,
            header::HOST,
            header::UPGRADE,
        ]
        .contains(&h)
            || h.as_str().starts_with("sec-websocket-")
        {
            return Err(error(format!(
                "hand header {name:?} is set by the WebSocket upgrade or the runner credential"
            )));
        }
        let v = HeaderValue::from_str(value)
            .map_err(|e| error(format!("invalid value for hand header {name:?}: {e}")))?;
        headers.append(h, v);
    }
    Ok(headers)
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DialStages {
    pub trust: Duration,
    pub dns: Duration,
    pub tcp: Duration,
    pub tls: Duration,
    pub upgrade: Duration,
}
impl DialStages {
    #[must_use]
    pub fn total(&self) -> Duration {
        self.trust + self.dns + self.tcp + self.tls + self.upgrade
    }
}

pub(super) async fn dial_staged(
    target: &crate::attachment::AttachmentTarget,
    headers: &HeaderMap,
    policy: SocketPolicy,
) -> Result<(DialedSocket, DialStages, Option<String>, bool), Dial> {
    validate_policy(policy).map_err(|e| Dial::Rejected(e, None))?;
    nanocode_tls::install_default_rustls_crypto_provider();
    let mut req = target
        .endpoint()
        .as_str()
        .into_client_request()
        .map_err(|e| Dial::Rejected(error(e), None))?;
    let mut bearer = HeaderValue::from_str(&format!("Bearer {}", target.bearer()))
        .map_err(|e| Dial::Rejected(error(e), None))?;
    bearer.set_sensitive(true);
    for (name, val) in headers {
        req.headers_mut().append(name, val.clone());
    }
    req.headers_mut().insert(header::AUTHORIZATION, bearer);
    req.headers_mut()
        .insert(WIRE_HEADER, HeaderValue::from_static(WIRE_ZSTD_STREAM));
    let mut stages = DialStages::default();
    let mut mark = nanocode_platform::now();
    let mut lap = |slot: &mut Duration| {
        let now = nanocode_platform::now();
        *slot = now - mark;
        mark = now;
    };
    let offered = req.headers().get(CATALOG_HEADER).cloned();
    let secure = req.uri().scheme_str() == Some("wss");
    let tls = if secure {
        Some(
            nanocode_tls::native_client_config()
                .await
                .map_err(|e| Dial::Failed(error(e)))?,
        )
    } else {
        None
    };
    lap(&mut stages.trust);
    let uri = req.uri().clone();
    let host = uri
        .host()
        .ok_or_else(|| Dial::Rejected(error("the brain URL has no host"), None))?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let port = uri.port_u16().unwrap_or(if secure { 443 } else { 80 });
    let (socket, held, zstd) = nanocode_platform::timeout(policy.request_timeout, async {
        let addrs: Vec<_> = nanocode_executor::lookup_host((host.as_str(), port))
            .await
            .map_err(|e| Dial::Failed(error(format!("resolving {host}: {e}"))))?
            .collect();
        lap(&mut stages.dns);
        let tcp = TcpStream::connect(addrs.as_slice())
            .await
            .map_err(|e| Dial::Failed(error(format!("connecting to {host}:{port}: {e}"))))?;
        tcp.set_nodelay(true).map_err(|e| Dial::Failed(error(e)))?;
        lap(&mut stages.tcp);
        let stream = match tls {
            Some(tls) => {
                let name = nanocode_tls::rustls::pki_types::ServerName::try_from(host.clone())
                    .map_err(|e| Dial::Rejected(error(e), None))?;
                MaybeTlsStream::Rustls(
                    nanocode_tls::connect(tls, name, tcp)
                        .await
                        .map_err(|e| Dial::Failed(error(format!("TLS with {host}: {e}"))))?,
                )
            }
            None => MaybeTlsStream::Plain(tcp),
        };
        lap(&mut stages.tls);
        let (socket, res) =
            nanocode_websocket::client_async_with_config(req, stream, Some(ws_config(policy)))
                .await
                .map_err(|e| match e {
                    nanocode_websocket::Error::Http(r)
                        if matches!(r.status().as_u16(), 401 | 403 | 410 | 426) =>
                    {
                        Dial::Rejected(
                            error(format!(
                                "brain rejected the runner credential with HTTP {}",
                                r.status()
                            )),
                            Some(r.status().as_u16()),
                        )
                    }
                    e => Dial::Failed(error(e)),
                })?;
        let zstd = negotiate_wire(res.headers().get(WIRE_HEADER).and_then(|v| v.to_str().ok()))
            == Some(WIRE_ZSTD_STREAM);
        let held = offered
            .filter(|o| res.headers().get(CATALOG_HEADER) == Some(o))
            .and_then(|h| h.to_str().ok().map(str::to_owned));
        lap(&mut stages.upgrade);
        Ok((socket, held, zstd))
    })
    .await
    .map_err(|e| Dial::Failed(error(e)))??;
    nanocode_trace::debug!(
        trust_ms = stages.trust.as_millis(),
        dns_ms = stages.dns.as_millis(),
        tcp_ms = stages.tcp.as_millis(),
        tls_ms = stages.tls.as_millis(),
        upgrade_ms = stages.upgrade.as_millis(),
        zstd,
        "dialed the brain"
    );
    Ok((socket, stages, held, zstd))
}

async fn accept(
    listener: &TcpListener,
    bearer: &str,
    policy: SocketPolicy,
) -> Result<(WebSocketStream<TcpStream>, bool), CodeModeHostError> {
    validate_policy(policy)?;
    if !listener.local_addr().map_err(error)?.ip().is_loopback() {
        return Err(error(
            "plaintext runner listeners require loopback; use a TLS proxy for remote access",
        ));
    }
    handshake(listener.accept().await.map_err(error)?.0, bearer, policy).await
}

async fn handshake(
    stream: TcpStream,
    bearer: &str,
    policy: SocketPolicy,
) -> Result<(WebSocketStream<TcpStream>, bool), CodeModeHostError> {
    validate_policy(policy)?;
    if bearer.is_empty() {
        return Err(error(
            "runner authentication failed: runner bearer must not be empty",
        ));
    }
    stream.set_nodelay(true).map_err(error)?;
    let (refused, zstd) = (AtomicBool::new(false), AtomicBool::new(false));
    let auth = |req: &server::Request, mut res: server::Response| {
        let (hdr, proto) = crate::attachment::extract_bearer_auth(req.headers());
        if proto.is_some() {
            res.headers_mut().insert(
                header::SEC_WEBSOCKET_PROTOCOL,
                HeaderValue::from_static("bearer"),
            );
        }
        if hdr.or(proto) == Some(bearer) {
            if negotiate_wire(req.headers().get(WIRE_HEADER).and_then(|v| v.to_str().ok()))
                == Some(WIRE_ZSTD_STREAM)
            {
                res.headers_mut()
                    .insert(WIRE_HEADER, HeaderValue::from_static(WIRE_ZSTD_STREAM));
                zstd.store(true, Ordering::Relaxed);
            }
            Ok(res)
        } else if hdr.is_none() && proto.is_some() {
            refused.store(true, Ordering::Relaxed);
            Ok(res)
        } else {
            let mut rej = server::ErrorResponse::new(Some(REFUSED_CREDENTIAL.into()));
            *rej.status_mut() = StatusCode::UNAUTHORIZED;
            Err(rej)
        }
    };
    let mut socket = nanocode_platform::timeout(
        policy.request_timeout,
        nanocode_websocket::accept_hdr_async_with_config(stream, auth, Some(ws_config(policy))),
    )
    .await
    .map_err(|e| error(format!("runner WebSocket upgrade: {e}")))?
    .map_err(|e| match &e {
        nanocode_websocket::Error::Http(r) if r.status() == StatusCode::UNAUTHORIZED => {
            error(format!("runner authentication failed: {e}"))
        }
        _ => error(format!("runner WebSocket upgrade: {e}")),
    })?;
    if refused.load(Ordering::Relaxed) {
        let close = CloseFrame {
            code: CloseCode::Policy,
            reason: REFUSED_CREDENTIAL.into(),
        };
        let _ = nanocode_platform::timeout(policy.request_timeout, socket.close(Some(close))).await;
        return Err(error(format!(
            "runner authentication failed: {REFUSED_CREDENTIAL} (WebSocket close code {})",
            CloseCode::Policy
        )));
    }
    Ok((socket, zstd.load(Ordering::Relaxed)))
}

async fn read_frames<S: Stream<Item = Result<Message, nanocode_websocket::Error>> + Unpin>(
    socket: &mut S,
    liveness: &Liveness,
    mut decoder: Option<&mut WireDecoder>,
) -> Result<Option<Vec<String>>, CodeModeHostError> {
    while let Some(msg) = socket.next().await {
        let msg = msg.map_err(error)?;
        liveness.touch();
        match msg {
            Message::Binary(bytes) => {
                let Some(dec) = decoder.as_deref_mut() else {
                    return Err(error(
                        "remote code mode received unexpected WebSocket frame type",
                    ));
                };
                liveness.heard.fire();
                let frames = dec.decode(&bytes)?;
                if !frames.is_empty() {
                    return Ok(Some(frames));
                }
            }
            Message::Text(text) => {
                if decoder.is_some() {
                    return Err(error(
                        "remote code mode received unexpected WebSocket frame type",
                    ));
                }
                liveness.heard.fire();
                return Ok(Some(vec![text.into()]));
            }
            Message::Close(frame) => {
                if let Some(f) = &frame {
                    liveness
                        .close_code
                        .store(u16::from(f.code), Ordering::Relaxed);
                }
                return match frame.filter(|f| !f.reason.is_empty()) {
                    Some(f) => Err(error(f.reason.as_str())),
                    None => Ok(None),
                };
            }
            Message::Ping(_) => liveness.heard.fire(),
            Message::Pong(_) => {}
            _ => {
                return Err(error(
                    "remote code mode received unexpected WebSocket frame type",
                ));
            }
        }
    }
    Ok(None)
}

async fn write_batch<
    S: Sink<Message, Error = nanocode_websocket::Error> + Unpin,
    T: nanocode_code_mode::remote::wire::WireText,
>(
    socket: &mut S,
    frames: &[T],
    encoder: Option<&mut WireEncoder>,
    policy: SocketPolicy,
) -> Result<(), CodeModeHostError> {
    let chunk_limit = policy.max_frame_bytes.min(WIRE_CHUNK_BYTES_MAX);
    nanocode_platform::timeout(policy.request_timeout, async {
        match encoder {
            Some(enc) => {
                for bytes in enc.encode_batch_chunks(frames, chunk_limit) {
                    socket.feed(Message::Binary(bytes)).await?;
                }
            }
            None => {
                for frame in frames {
                    socket
                        .feed(Message::text(frame.as_wire_str().to_owned()))
                        .await?;
                }
            }
        }
        socket.flush().await
    })
    .await
    .map_err(|_| error("remote write deadline elapsed"))?
    .map_err(error)
}

struct Writer(nanocode_executor::JoinHandle<Result<(), CodeModeHostError>>);
impl Drop for Writer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn spawn_writer<
    S: Sink<Message, Error = nanocode_websocket::Error> + Unpin + Send + 'static,
    T: nanocode_code_mode::remote::wire::WireText + Send + Sync + 'static,
>(
    mut sink: S,
    policy: SocketPolicy,
    liveness: Arc<Liveness>,
    reason: Arc<Atom<Option<&'static str>>>,
    mut encoder: Option<WireEncoder>,
) -> (mpsc::UnboundedSender<T>, Writer) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let task = nanocode_platform::spawn_task(async move {
        let period = policy.request_timeout / 2;
        let mut heartbeat =
            nanocode_platform::interval_at(nanocode_platform::now() + period, period);
        heartbeat.set_missed_tick_behavior(nanocode_platform::MissedTickBehavior::Delay);
        let mut frames = Vec::with_capacity(16);
        loop {
            nanocode_sync::select! {
                _ = heartbeat.tick() => {
                    let started_us = liveness.elapsed_us();
                    nanocode_platform::timeout(policy.request_timeout, sink.send(Message::Ping(Default::default())))
                        .await
                        .map_err(|_| error("remote write deadline elapsed"))?
                        .map_err(error)?;
                    liveness.probe_sent(started_us);
                }
                frame = rx.recv() => match frame {
                    Some(frame) => {
                        frames.push(frame);
                        while let Ok(f) = rx.try_recv() { frames.push(f); }
                        let res = write_batch(&mut sink, &frames, encoder.as_mut(), policy).await;
                        frames.clear();
                        res?;
                    }
                    None => {
                        let close = (*reason.get()).map(|r| CloseFrame { code: CloseCode::Policy, reason: r.into() });
                        nanocode_platform::timeout(policy.request_timeout, sink.send(Message::Close(close)))
                            .await
                            .map_err(|_| error("remote write deadline elapsed"))?
                            .map_err(error)?;
                        return Ok(());
                    }
                },
            }
        }
    });
    (tx, Writer(task))
}

impl SocketTransport {
    pub async fn connect(
        target: crate::attachment::AttachmentTarget,
        policy: SocketPolicy,
    ) -> Result<Self, CodeModeHostError> {
        let (socket, zstd) = connect(target, policy).await?;
        Self::start(
            socket,
            None,
            zstd.then(|| WireDecoder::new(policy.max_frame_bytes)),
            policy,
            Some(policy.request_timeout),
        )
        .await
    }
    pub async fn accept(
        listener: &TcpListener,
        bearer: &str,
        policy: SocketPolicy,
    ) -> Result<Self, CodeModeHostError> {
        let (socket, zstd) = accept(listener, bearer, policy).await?;
        Self::start(
            socket,
            None,
            zstd.then(|| WireDecoder::new(policy.max_frame_bytes)),
            policy,
            Some(policy.request_timeout),
        )
        .await
    }
    pub(crate) async fn established<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
        socket: WebSocketStream<S>,
        catalog: String,
        decoder: Option<WireDecoder>,
        policy: SocketPolicy,
        operation_timeout: Option<Duration>,
    ) -> Result<Self, CodeModeHostError> {
        validate_policy(policy)?;
        Self::start(socket, Some(catalog), decoder, policy, operation_timeout).await
    }
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.catalog.definitions.clone()
    }
    pub(crate) fn name(&self) -> Option<&str> {
        self.catalog.name.as_deref()
    }
    pub fn workspace(&self) -> Option<&str> {
        self.catalog.workspace.as_deref()
    }
    pub(crate) fn closed(&self) -> watch::Receiver<Option<String>> {
        self.closed.subscribe()
    }
    pub(crate) fn runtime_id(&self) -> Option<&str> {
        self.catalog.runtime_id.as_deref()
    }
    pub(crate) fn shutdown_handle(&self) -> SocketShutdown {
        self.shutdown.clone()
    }

    pub fn into_host(self) -> RemoteCodeModeHost {
        let catalog = RemoteCatalog {
            definitions: self.definitions(),
            name: self.catalog.name.clone(),
            workspace: self.catalog.workspace.clone(),
            runtime_id: self.catalog.runtime_id.clone(),
            max_frame_bytes: None,
            resumable: false,
            tool_selection: false,
            cancels_calls: false,
            caches_local_tools: false,
            job_notices: false,
            environment: self.catalog.environment.clone(),
            capabilities: self.catalog.capabilities.clone(),
            tools_only: self.catalog.tools_only,
            version: self.catalog.version.clone(),
            host: self.catalog.host.clone(),
        };
        RemoteCodeModeHost::new(self, catalog.definitions.clone()).described(&catalog)
    }

    async fn start<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
        mut socket: WebSocketStream<S>,
        catalog: Option<String>,
        mut decoder: Option<WireDecoder>,
        policy: SocketPolicy,
        operation_timeout: Option<Duration>,
    ) -> Result<Self, CodeModeHostError> {
        let liveness = Liveness::new();
        let mut buffered = Vec::new();
        let catalog = match catalog {
            Some(text) => RemoteCatalog::decode(&text, policy.max_frame_bytes)?,
            None => {
                let mut frames = nanocode_platform::timeout(
                    policy.request_timeout,
                    read_frames(&mut socket, &liveness, decoder.as_mut()),
                )
                .await
                .map_err(error)??
                .ok_or_else(|| error(NO_CATALOG))?;
                let first = frames.remove(0);
                buffered = frames;
                RemoteCatalog::decode(&first, policy.max_frame_bytes)?
            }
        };
        crate::host::validate_public_tool_catalog_names(
            catalog.definitions.iter().map(ToolDefinition::name),
        )
        .map_err(|e| {
            error(format!(
                "runner published an invalid code mode catalog: {e}"
            ))
        })?;
        let (sink, mut socket) = socket.split();
        let shutdown = SocketShutdown {
            token: Arc::new(Signal::new()),
            reason: Arc::default(),
        };
        let encoder = decoder.is_some().then(WireEncoder::new);
        let (wire, mut writer) = spawn_writer(
            sink,
            policy,
            Arc::clone(&liveness),
            Arc::clone(&shutdown.reason),
            encoder,
        );
        let (rx_tx, rx_rx) = mpsc::unbounded_channel();
        for text in buffered {
            let _ = rx_tx.send(Ok(text));
        }
        let stopped = Arc::clone(&shutdown.token);
        let liveness_r = Arc::clone(&liveness);
        let window = policy.request_timeout / 2;
        let (close_tx, mut close_rx) = nanocode_sync::oneshot::channel::<()>();
        let reader_task = nanocode_platform::spawn_task(async move {
            let watchdog = std::pin::pin!(liveness_r.watch(window));
            let mut watchdog = watchdog;
            loop {
                let stop_err = nanocode_sync::select! {
                    () = stopped.wait() => error(LOCAL_CLOSED),
                    _ = &mut close_rx => { let _ = (&mut writer.0).await; return; }
                    res = &mut writer.0 => match res { Ok(Ok(())) => error(LOCAL_CLOSED), Ok(Err(e)) => e, Err(e) => error(e) },
                    frames = read_frames(&mut socket, &liveness_r, decoder.as_mut()) => match frames {
                        Ok(Some(frames)) => {
                            for f in frames { if rx_tx.send(Ok(f)).is_err() { return; } }
                            continue;
                        }
                        Ok(None) => error(PEER_CLOSED),
                        Err(e) => error(format!("runner connection failed: {e}")),
                    },
                    () = watchdog.as_mut() => error(format!("runner connection failed: {UNRESPONSIVE}")),
                };
                let _ = rx_tx.send(Err(stop_err));
                return;
            }
        });
        let (client, driver) = RemoteClient::new(
            SocketLink {
                rx: Slot::new(Some(rx_rx)),
                pending_error: Slot::new(None),
                close_tx: Slot::new(Some(close_tx)),
                reader_task: Slot::new(Some(reader_task)),
                wire: Atom::new(Some(wire)),
                tool_selection: catalog.tool_selection,
                caches_local_tools: catalog.caches_local_tools,
                max_frame_bytes: catalog
                    .max_frame_bytes
                    .map_or(policy.max_frame_bytes, |p| p.min(policy.max_frame_bytes)),
            },
            operation_timeout,
        );
        let closed = Arc::new(watch::channel(None).0);
        let published = Arc::clone(&closed);
        nanocode_platform::spawn_task(async move {
            published.send_replace(Some(driver.await));
        });
        Ok(Self {
            client,
            closed,
            catalog,
            _shutdown: FireOnDrop(Arc::clone(&shutdown.token)),
            shutdown,
        })
    }
}

struct SocketRxGuard<'a> {
    slot: &'a Slot<mpsc::UnboundedReceiver<Result<String, CodeModeHostError>>>,
    rx: Option<mpsc::UnboundedReceiver<Result<String, CodeModeHostError>>>,
}
impl Drop for SocketRxGuard<'_> {
    fn drop(&mut self) {
        if let Some(rx) = self.rx.take() {
            self.slot.put(rx);
        }
    }
}

struct SocketLink {
    rx: Slot<mpsc::UnboundedReceiver<Result<String, CodeModeHostError>>>,
    pending_error: Slot<CodeModeHostError>,
    close_tx: Slot<nanocode_sync::oneshot::Sender<()>>,
    reader_task: Slot<nanocode_executor::JoinHandle<()>>,
    wire: Atom<Option<mpsc::UnboundedSender<String>>>,
    max_frame_bytes: usize,
    tool_selection: bool,
    caches_local_tools: bool,
}
impl Drop for SocketLink {
    fn drop(&mut self) {
        if let Some(t) = self.reader_task.take() {
            t.abort();
        }
    }
}

impl SocketLink {
    async fn receive_texts(&self) -> Result<Vec<String>, CodeModeHostError> {
        if let Some(e) = self.pending_error.take() {
            return Err(e);
        }
        let mut guard = SocketRxGuard {
            slot: &self.rx,
            rx: Some(self.rx.take().ok_or_else(|| error(LOCAL_CLOSED))?),
        };
        let rx = guard.rx.as_mut().expect("receiver is held");
        let first = match rx.recv().await {
            Some(Ok(text)) => text,
            Some(Err(e)) => return Err(e),
            None => return Err(error(PEER_CLOSED)),
        };
        let mut frames = vec![first];
        while let Ok(item) = rx.try_recv() {
            match item {
                Ok(text) => frames.push(text),
                Err(e) => {
                    self.pending_error.put(e);
                    break;
                }
            }
        }
        Ok(frames)
    }
}

impl RemoteLink for SocketLink {
    fn supports_tool_selection(&self) -> bool {
        self.tool_selection
    }
    fn caches_local_tools(&self) -> bool {
        self.caches_local_tools
    }
    fn send(
        &self,
        frames: Vec<Frame>,
        delivery: RemoteDelivery,
    ) -> HostFuture<'_, Result<(), CodeModeHostError>> {
        self.send_encoded(frames.into_iter().map(|f| (f, None)).collect(), delivery)
    }
    fn send_encoded(
        &self,
        frames: Vec<(Frame, Option<String>)>,
        _delivery: RemoteDelivery,
    ) -> HostFuture<'_, Result<(), CodeModeHostError>> {
        let sent = frames
            .into_iter()
            .map(|(f, text)| text.map_or_else(|| f.encode(self.max_frame_bytes), Ok))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| CodeModeHostError::unsent(e.message()))
            .and_then(|texts| match &*self.wire.get() {
                Some(wire) => texts.into_iter().enumerate().try_for_each(|(i, text)| {
                    wire.send(text).map_err(|e| {
                        if i == 0 {
                            CodeModeHostError::unsent(e.to_string())
                        } else {
                            error(e)
                        }
                    })
                }),
                None => Err(CodeModeHostError::unsent(LOCAL_CLOSED)),
            });
        Box::pin(std::future::ready(sent))
    }
    fn max_frame_bytes(&self) -> Option<usize> {
        Some(self.max_frame_bytes)
    }
    fn receive(&self) -> HostFuture<'_, Result<Vec<Frame>, CodeModeHostError>> {
        Box::pin(async move {
            self.receive_texts()
                .await?
                .into_iter()
                .map(|t| Frame::decode(&t, self.max_frame_bytes))
                .collect()
        })
    }
    fn receive_raw(&self) -> Option<HostFuture<'_, Result<Vec<String>, CodeModeHostError>>> {
        Some(Box::pin(self.receive_texts()))
    }
    fn close<'a>(&'a self, _reason: &'a str) -> HostFuture<'a, ()> {
        Box::pin(async move {
            self.wire.set(None);
            if let Some(tx) = self.close_tx.take() {
                let _ = tx.send(());
            }
            if let Some(task) = self.reader_task.take() {
                let _ = task.await;
            }
        })
    }
}

impl RemoteTransport for SocketTransport {
    fn supports_tool_selection(&self) -> bool {
        self.client.supports_tool_selection()
    }
    fn request<'a>(
        &'a self,
        op: RemoteOperation,
        tools: Vec<Arc<dyn Tool>>,
        obs: Option<&'a mut dyn CodeModeObserver>,
    ) -> HostFuture<'a, Result<Option<CodeModeExecution>, CodeModeHostError>> {
        self.client.request(op, tools, obs)
    }
    fn call(&self, op: RemoteOperation) -> HostFuture<'_, Result<Value, CodeModeHostError>> {
        self.client.call(op)
    }
    fn call_output(
        &self,
        op: RemoteOperation,
        barrier: Option<Arc<dyn RemoteBarrier>>,
    ) -> HostFuture<'_, Result<ToolOutput, CodeModeHostError>> {
        self.client.call_output(op, barrier)
    }
    fn route_hands(&self, hands: Arc<dyn HandCalls>) {
        self.client.route_hands(hands);
    }
    fn notify(&self, op: RemoteOperation) -> Result<(), CodeModeHostError> {
        self.client.notify(op)
    }
    fn detach_turn(
        &self,
        session_id: &str,
        factory: &mut (dyn FnMut(&str) -> Box<dyn CodeModeObserver> + Send),
    ) -> Result<(), CodeModeHostError> {
        self.client.detach_turn(session_id, factory)
    }
}

struct NativeHost {
    workspace: PathBuf,
    tools: crate::Tools,
}

impl HandHost for NativeHost {
    fn definitions(&self) -> HostFuture<'_, Vec<ToolDefinition>> {
        Box::pin(async move {
            let rt = ToolRuntime::new_with_tools(self.workspace.clone(), Vec::new(), &self.tools);
            let defs = rt.registered_code_mode_definitions();
            rt.control().cancel().await;
            defs
        })
    }
    fn workspace(&self) -> Option<String> {
        Some(self.workspace.display().to_string())
    }
    fn environment(&self) -> Option<HandEnvironment> {
        Some(HandEnvironment {
            git_repository: Some(self.workspace.ancestors().any(|d| d.join(".git").exists())),
            ..local_environment()
        })
    }
    fn selects_tools(&self) -> bool {
        !self.tools.has_dynamic_providers()
    }
    fn open(
        &self,
        session_id: &str,
        excluded: Vec<String>,
        brain: HandBrain,
    ) -> Result<Arc<dyn HandSession>, CodeModeHostError> {
        let hands = brain.hand_calls();
        let tools = self
            .tools
            .clone()
            .excluding_code_tools(excluded)
            .into_builder()
            .provider(BrainProvider(brain))
            .hand_calls(hands)
            .build()
            .map_err(error)?;
        Ok(Arc::new(NativeSession {
            runtime: Arc::new(ToolRuntime::new_with_tools(
                self.workspace.clone(),
                Vec::new(),
                &tools,
            )),
            session_id: Arc::from(session_id),
        }))
    }
    fn end_turn<'a>(
        &'a self,
        session_id: &'a str,
        turn_id: &'a str,
        hook: &'a str,
    ) -> HostFuture<'a, ()> {
        let tools: Vec<_> = self.tools.registered_tools().cloned().collect();
        Box::pin(async move {
            for tool in tools {
                if let Err(issue) = tool.end_turn(session_id, turn_id, hook).await {
                    nanocode_trace::warn!(%issue, tool = tool.definition().name(), "hand tool turn cleanup failed; not retried");
                }
            }
        })
    }
    fn spawn(&self, task: HostFuture<'static, ()>) {
        nanocode_platform::spawn_task(task);
    }
    fn peer(&self, op: PeerOperation) -> HostFuture<'_, Result<Value, CodeModeHostError>> {
        let ws = self.workspace.clone();
        Box::pin(async move { super::peer::execute_peer(&ws, op).await })
    }
}

fn with_notices(mut output: ToolOutput, notices: Vec<String>) -> ToolOutput {
    if notices.is_empty() {
        return output;
    }
    let mut content =
        match std::mem::replace(&mut output.output, ToolOutputBody::Content(Vec::new())) {
            ToolOutputBody::Text(text) => vec![ToolOutputContent::InputText { text }],
            ToolOutputBody::Content(c) => c,
        };
    content.extend(
        notices
            .into_iter()
            .map(|text| ToolOutputContent::InputText { text }),
    );
    output.output = ToolOutputBody::Content(content);
    output
}

struct NativeSession {
    runtime: Arc<ToolRuntime>,
    session_id: Arc<str>,
}

impl HandSession for NativeSession {
    fn execute<'a>(
        &'a self,
        source: &'a str,
        ctx: OwnedToolContext,
        obs: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        Box::pin(
            self.runtime
                .execute_code_owned_with_updates(source, ctx, obs),
        )
    }
    fn wait<'a>(
        &'a self,
        input: &'a str,
        ctx: OwnedToolContext,
        obs: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        Box::pin(async move {
            self.runtime
                .wait_for_code_with_updates(input, ctx.as_context(), obs)
                .await
        })
    }
    fn call<'a>(
        &'a self,
        name: &'a str,
        input: Value,
        ctx: OwnedToolContext,
    ) -> HostFuture<'a, ToolOutput> {
        Box::pin(async move {
            let ctx = ctx.as_context();
            let out = self.runtime.execute_nested_tool(name, input, ctx).await;
            if ctx.call_id().contains("/code-") {
                return out;
            }
            with_notices(out, self.runtime.session_notices(ctx.session_id()))
        })
    }
    fn cancel<'a>(&'a self, obs: &'a mut dyn CodeModeObserver) -> HostFuture<'a, ()> {
        Box::pin(async move { self.runtime.control().cancel_with_updates(obs).await })
    }
    fn cancel_turn<'a>(&'a self, obs: &'a mut dyn CodeModeObserver) -> HostFuture<'a, ()> {
        Box::pin(async move { self.runtime.control().cancel_turn_with_updates(obs).await })
    }
    fn detach_turn<'a>(&'a self, obs: DetachedObservers<'a>) -> HostFuture<'a, ()> {
        Box::pin(async move { self.runtime.control().detach_turn_with_updates(obs).await })
    }
    fn begin_turn(&self) {
        self.runtime.control().begin_turn();
    }
    fn preempt(&self) -> HostFuture<'_, ()> {
        Box::pin(async move { self.runtime.control().preempt_turn().await })
    }
    fn settle_preempt(&self) {
        self.runtime.control().settle_preempt();
    }
    fn running_tasks(&self) -> Vec<RunningTask> {
        self.runtime.running_tasks()
    }
    fn notices<'a>(&'a self, session_id: &'a str, wait: Duration) -> HostFuture<'a, JobNotices> {
        Box::pin(async move {
            let notices = self.runtime.session_notices(session_id);
            if notices.is_empty() && self.runtime.session_busy(session_id) {
                nanocode_sync::select! {
                    () = self.runtime.session_notice(session_id) => {}
                    () = nanocode_platform::sleep(wait) => {}
                }
                return JobNotices {
                    notices: self.runtime.session_notices(session_id),
                    busy: self.runtime.session_busy(session_id),
                };
            }
            JobNotices {
                busy: self.runtime.session_busy(session_id),
                notices,
            }
        })
    }
    fn close(&self) -> HostFuture<'_, ()> {
        Box::pin(async move {
            self.runtime.control().cancel().await;
            self.runtime.close_session(&self.session_id).await;
        })
    }
}

struct BrainProvider(HandBrain);
impl crate::runtime::DynamicToolProvider for BrainProvider {
    fn available_definitions(&self) -> Vec<ToolDefinition> {
        self.0.definitions()
    }
    fn execute<'a, 'b, 'c, 'r>(
        &'a self,
        name: &'b str,
        input: Value,
        ctx: ToolContext<'c>,
    ) -> BoxFuture<'r, Option<ToolOutput>>
    where
        'a: 'r,
        'b: 'r,
        'c: 'r,
        Self: 'r,
    {
        Box::pin(async move { self.0.execute(name, input, ctx).await })
    }
}

pub(super) fn hand_core(
    workspace: PathBuf,
    tools: crate::Tools,
    options: ExecutorOptions,
    activity: HandActivity,
) -> HandCore {
    let (core, driver) =
        HandCore::new(Arc::new(NativeHost { workspace, tools }), options, activity);
    nanocode_platform::spawn_task(driver);
    core
}

pub(super) fn serving(tools: &crate::Tools) -> HandActivity {
    HandActivity::new(tools.registered_tools().map(Arc::downgrade).collect())
}

const fn policy_options(policy: SocketPolicy) -> ExecutorOptions {
    ExecutorOptions {
        name: None,
        runtime_id: None,
        callback_timeout: Some(policy.request_timeout),
        callback_hold: None,
        device: None,
        tools_only: false,
        environment: None,
        moves: false,
        version: None,
        host_info: None,
    }
}

pub async fn serve_connect(
    target: crate::attachment::AttachmentTarget,
    workspace: &Path,
    tools: crate::Tools,
    policy: SocketPolicy,
) -> Result<(), CodeModeHostError> {
    serve_connect_with(target, workspace, tools, policy, policy_options(policy)).await
}
pub async fn serve_accept(
    listener: &TcpListener,
    bearer: &str,
    workspace: &Path,
    tools: crate::Tools,
    policy: SocketPolicy,
) -> Result<(), CodeModeHostError> {
    let (socket, zstd) = accept(listener, bearer, policy).await?;
    serve_once(
        socket,
        workspace,
        tools,
        policy,
        policy_options(policy),
        HandActivity::default(),
        None,
        zstd,
        || {},
    )
    .await
}
pub async fn serve_connect_with(
    target: crate::attachment::AttachmentTarget,
    workspace: &Path,
    tools: crate::Tools,
    policy: SocketPolicy,
    options: ExecutorOptions,
) -> Result<(), CodeModeHostError> {
    let (socket, zstd) = connect(target, policy).await?;
    serve_once(
        socket,
        workspace,
        tools,
        policy,
        options,
        HandActivity::default(),
        None,
        zstd,
        || {},
    )
    .await
}
pub async fn serve_stream(
    stream: TcpStream,
    bearer: &str,
    workspace: &Path,
    tools: crate::Tools,
    policy: SocketPolicy,
    options: ExecutorOptions,
) -> Result<(), CodeModeHostError> {
    serve_tracked_stream(
        stream,
        bearer,
        workspace,
        tools,
        policy,
        options,
        HandActivity::default(),
        None,
        || {},
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn serve_tracked_stream(
    stream: TcpStream,
    bearer: &str,
    workspace: &Path,
    tools: crate::Tools,
    policy: SocketPolicy,
    options: ExecutorOptions,
    activity: HandActivity,
    meter: Option<Arc<Meter>>,
    heard: impl FnOnce() + Send,
) -> Result<(), CodeModeHostError> {
    let (socket, zstd) = handshake(stream, bearer, policy).await?;
    serve_once(
        socket, workspace, tools, policy, options, activity, meter, zstd, heard,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn serve_once<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    socket: WebSocketStream<S>,
    workspace: &Path,
    tools: crate::Tools,
    policy: SocketPolicy,
    options: ExecutorOptions,
    activity: HandActivity,
    meter: Option<Arc<Meter>>,
    zstd: bool,
    heard: impl FnOnce() + Send,
) -> Result<(), CodeModeHostError> {
    let core = hand_core(workspace.to_owned(), tools, options, activity);
    let served = serve(
        socket,
        &core,
        policy,
        meter,
        Role::Current,
        None,
        zstd,
        heard,
        || {},
    )
    .await;
    core.reset().await;
    served.result
}

pub(super) struct Served {
    pub(super) result: Result<(), CodeModeHostError>,
    pub(super) close_code: Option<u16>,
    pub(super) heard: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    Current,
    Standby,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn serve<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    socket: WebSocketStream<S>,
    core: &HandCore,
    policy: SocketPolicy,
    meter: Option<Arc<Meter>>,
    role: Role,
    held: Option<String>,
    zstd: bool,
    heard: impl FnOnce() + Send,
    moved: impl FnOnce() + Send,
) -> Served {
    let liveness = Liveness::new();
    let result = serve_link(
        socket, core, policy, meter, &liveness, role, held, zstd, heard, moved,
    )
    .await;
    Served {
        result,
        close_code: liveness.close_code(),
        heard: liveness.heard.is_fired(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn serve_link<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    mut socket: WebSocketStream<S>,
    core: &HandCore,
    policy: SocketPolicy,
    meter: Option<Arc<Meter>>,
    liveness: &Arc<Liveness>,
    role: Role,
    held: Option<String>,
    zstd: bool,
    heard: impl FnOnce() + Send,
    moved: impl FnOnce() + Send,
) -> Result<(), CodeModeHostError> {
    let (mut heard, mut moved, mut moving) = (Some(heard), Some(moved), false);
    let mut encoder = zstd.then(WireEncoder::new);
    let mut decoder = zstd.then(|| WireDecoder::new(policy.max_frame_bytes));
    let catalog = core.held_catalog(policy.max_frame_bytes, held).await?;
    let catalog = meter
        .as_ref()
        .map_or(catalog.clone(), |m| m.catalog(catalog));
    write_batch(&mut socket, &[catalog], encoder.as_mut(), policy).await?;
    let (sink, mut socket) = socket.split();
    let mut watchdog = std::pin::pin!(liveness.watch(policy.request_timeout / 2));
    let (wire, mut writer) =
        spawn_writer::<_, Arc<String>>(sink, policy, Arc::clone(liveness), Arc::default(), encoder);
    let answers = wire.clone();
    let mut conn = match &meter {
        Some(meter) => {
            let (metered, mut frames) = mpsc::unbounded_channel::<String>();
            let meter = Arc::clone(meter);
            nanocode_platform::spawn_task(async move {
                while let Some(f) = frames.recv().await {
                    if wire.send(Arc::new(meter.stamp(f))).is_err() {
                        return;
                    }
                }
            });
            match role {
                Role::Current => core.connect(metered, policy.max_frame_bytes),
                Role::Standby => core.standby(metered, policy.max_frame_bytes),
            }
        }
        None => match role {
            Role::Current => core.connect_shared(wire, policy.max_frame_bytes),
            Role::Standby => core.standby_shared(wire, policy.max_frame_bytes),
        },
    };
    let mut open = true;
    let res = async {
        loop {
            nanocode_sync::select! {
                res = &mut writer.0 => return res.map_err(error)?.map(|()| false),
                () = liveness.heard.wait(), if heard.is_some() => {
                    if role == Role::Standby { core.promote(conn.id); }
                    if let Some(h) = heard.take() { h(); }
                }
                hint = &mut conn.moved, if moved.is_some() => {
                    if let (Ok(()), Some(m)) = (hint, moved.take()) { moving = true; m(); }
                }
                failed = &mut conn.failed, if open => match failed {
                    Ok(issue) => return Err(issue),
                    Err(_) if moving => return Ok(true),
                    Err(_) => open = false,
                },
                texts = async {
                    nanocode_sync::select! {
                        t = read_frames(&mut socket, liveness, decoder.as_mut()) => t,
                        () = watchdog.as_mut() => Err(error(UNRESPONSIVE)),
                    }
                } => {
                    let Some(texts) = texts? else { return Ok(false); };
                    for text in texts {
                        if let Some(m) = &meter && let Screened::Answer(ans) = m.screen(&text) {
                            let _ = answers.send(Arc::new(ans));
                            continue;
                        }
                        core.receive(conn.id, serde_json::from_str(&text).map_err(error)?);
                    }
                }
            }
        }
    }
    .await;
    core.closed(conn.id).await;
    if res? {
        drop(answers);
        let _ = nanocode_platform::timeout(LEAVE_CLOSE, &mut writer.0).await;
    }
    Ok(())
}
