use std::{
    collections::{BTreeMap, HashSet},
    fmt,
    path::{Path, PathBuf},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nanocode_executor::{AbortHandle, JoinHandle, JoinSet, TcpListener, TcpStream};
use nanocode_http::types::{HeaderValue, StatusCode, header};
use nanocode_sync::{Atom, Ordered, Signal, Slot, StreamExt, future::BoxFuture, mpsc, watch};
use nanocode_websocket::{
    CloseCode, CloseFrame, Message,
    server::{ErrorResponse, Request, Response},
};

use super::{
    AttachmentError, AttachmentTarget, RemoteMode, RemoteRunner, RunnerConnection, TextFrames,
    build_ws_request, catalog_err, catalog_wait_error, dial_upgrade_error, driver,
    extract_bearer_auth, host::DialedSocket, reconnect_delay, routing::Route, transport_err,
    websocket_upgrade_error,
};
use crate::{
    embedded::CodeModeHost,
    remote::{
        CodeModeExecutors, SocketPolicy, SocketShutdown, SocketTransport, WIRE_HEADER,
        WIRE_ZSTD_STREAM, WireDecoder, negotiate_wire,
    },
};

const T: &str = "nanocode_code_mode::attachment";
const UNNAMED_EXECUTOR: &str = "executor";
const DUPLICATE_EXECUTOR: &str = "another runner already uses this name; pass a different --name";

fn validate_workspace(ws: Option<&Path>) -> Result<(), AttachmentError> {
    if ws.is_some_and(|w| !w.is_absolute()) {
        return Err(catalog_err("runner workspace override must be absolute"));
    }
    Ok(())
}

#[derive(Clone)]
pub struct Runner {
    endpoint: String,
    token: String,
    name: String,
    named: bool,
    mode: RemoteMode,
    timeout: Option<Duration>,
    connect_within: Option<Duration>,
    workspace: Option<PathBuf>,
}

pub struct RunnerSpec {
    pub endpoint: String,
    pub token: String,
    pub name: Option<String>,
    pub replace: bool,
    pub call_timeout: Option<Duration>,
}

impl Runner {
    pub fn spec(&self) -> RunnerSpec {
        RunnerSpec {
            endpoint: self.endpoint.clone(),
            token: self.token.clone(),
            name: self.named.then(|| self.name.clone()),
            replace: self.mode == RemoteMode::Replace,
            call_timeout: self.timeout,
        }
    }
    pub fn workspace(mut self, ws: impl Into<PathBuf>) -> Self {
        self.workspace = Some(ws.into());
        self
    }
    pub fn validate(&self) -> Result<(), AttachmentError> {
        validate_workspace(self.workspace.as_deref())?;
        AttachmentTarget::new(&self.endpoint, self.token.clone())?;
        let remote = RemoteRunner::new(&self.name)?;
        if let Some(t) = self.timeout {
            remote.with_call_timeout(t)?;
        }
        Ok(())
    }
    pub fn connect(url: impl Into<String>) -> Self {
        Self {
            endpoint: url.into(),
            token: String::new(),
            name: "runner".into(),
            named: false,
            mode: RemoteMode::Alongside,
            timeout: None,
            connect_within: None,
            workspace: None,
        }
    }
    pub fn token(mut self, token: impl Into<String>) -> Self {
        self.token = token.into();
        self
    }
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self.named = true;
        self
    }
    pub const fn alongside(mut self) -> Self {
        self.mode = RemoteMode::Alongside;
        self
    }
    pub const fn replace(mut self) -> Self {
        self.mode = RemoteMode::Replace;
        self
    }
    pub const fn call_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
    pub const fn connect_within(mut self, limit: Duration) -> Self {
        self.connect_within = Some(limit);
        self
    }
}

impl fmt::Debug for Runner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Runner")
            .field("endpoint", &self.endpoint)
            .field("name", &self.name)
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub struct RunnerServerConfig {
    address: String,
    token: Option<String>,
    timeout: Option<Duration>,
    mode: RemoteMode,
    workspace: Option<PathBuf>,
    session: Option<String>,
}

impl RunnerServerConfig {
    pub fn workspace(mut self, ws: impl Into<PathBuf>) -> Self {
        self.workspace = Some(ws.into());
        self
    }
    pub fn validate(&self) -> Result<(), AttachmentError> {
        validate_workspace(self.workspace.as_deref())?;
        if self.address.trim().is_empty() {
            return Err(transport_err("runner listen address must not be empty"));
        }
        if self.token.as_ref().is_some_and(|t| t.trim().is_empty()) {
            return Err(AttachmentError::Authentication(
                "bearer credential must not be empty".into(),
            ));
        }
        if let Some(t) = self.timeout {
            RemoteRunner::new("validation")?.with_call_timeout(t)?;
        }
        Ok(())
    }
    pub fn listen(address: impl Into<String>) -> Self {
        Self {
            address: address.into(),
            token: None,
            timeout: None,
            workspace: None,
            mode: RemoteMode::Alongside,
            session: None,
        }
    }
    pub fn token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }
    pub fn session(mut self, session_id: impl Into<String>) -> Self {
        self.session = Some(session_id.into());
        self
    }
    pub const fn alongside(mut self) -> Self {
        self.mode = RemoteMode::Alongside;
        self
    }
    pub const fn replace(mut self) -> Self {
        self.mode = RemoteMode::Replace;
        self
    }
    pub const fn call_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

impl fmt::Debug for RunnerServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunnerServerConfig")
            .field("address", &self.address)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RunnerStatus {
    Connecting,
    Ready,
    Disconnected,
    Failed(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunnerProtocol {
    Tools,
    CodeMode,
}

#[derive(Clone, Debug)]
pub struct RunnerInfo {
    pub name: String,
    pub endpoint: String,
    pub mode: RemoteMode,
    pub status: RunnerStatus,
    pub workspace: Option<PathBuf>,
    pub tool_count: usize,
    pub protocol: RunnerProtocol,
}

#[derive(Clone, Debug)]
pub enum RunnerEvent {
    StatusChanged { info: RunnerInfo },
    Failed { name: String, error: String },
}

pub type Started = watch::Receiver<Option<Result<(), AttachmentError>>>;

#[derive(Clone)]
pub struct RunnerPool {
    inner: Arc<PoolInner>,
    model_management: bool,
}
impl Default for RunnerPool {
    fn default() -> Self {
        Self {
            inner: Arc::default(),
            model_management: true,
        }
    }
}

struct PoolInner {
    state: Atom<PoolState>,
    events: Ordered<Vec<RunnerEvent>>,
    subscribers: Atom<Vec<mpsc::UnboundedSender<RunnerEvent>>>,
    code_mode: CodeModeExecutors,
}
impl Default for PoolInner {
    fn default() -> Self {
        Self {
            state: Atom::default(),
            events: Ordered::new(1),
            subscribers: Atom::default(),
            code_mode: CodeModeExecutors::default(),
        }
    }
}

#[derive(Clone, Default)]
struct PoolState {
    revision: u64,
    runners: BTreeMap<String, Arc<Entry>>,
    executors: BTreeMap<String, Arc<ExecutorEntry>>,
    revocations: HashSet<(String, Box<str>)>,
    servers: Vec<Arc<ServerInner>>,
    closed: bool,
}

struct ExecutorEntry {
    config: Option<Runner>,
    endpoint: String,
    mode: RemoteMode,
    status: watch::Sender<RunnerStatus>,
    workspace: Option<PathBuf>,
    tool_count: usize,
    identity: Arc<()>,
    runtime_id: Option<Box<str>>,
    shutdown: SocketShutdown,
    closed: watch::Receiver<Option<String>>,
    host: Arc<dyn CodeModeHost>,
    monitor: Slot<AbortHandle>,
}
impl Drop for ExecutorEntry {
    fn drop(&mut self) {
        self.shutdown.close();
        if let Some(m) = self.monitor.take() {
            m.abort();
        }
    }
}
impl ExecutorEntry {
    fn info(&self, name: &str) -> RunnerInfo {
        RunnerInfo {
            name: name.into(),
            endpoint: self.endpoint.clone(),
            mode: self.mode,
            status: self.status.borrow().clone(),
            workspace: self.workspace.clone(),
            tool_count: self.tool_count,
            protocol: RunnerProtocol::CodeMode,
        }
    }
}

struct Entry {
    remote: RemoteRunner,
    endpoint: String,
    mode: RemoteMode,
    status: watch::Sender<RunnerStatus>,
    connection: Slot<RunnerConnection>,
    cancel: Arc<Signal>,
    monitor: Slot<AbortHandle>,
    identity: Arc<()>,
    active: AtomicBool,
    workspace: Option<PathBuf>,
}
impl Drop for Entry {
    fn drop(&mut self) {
        self.cancel.fire();
        if let Some(m) = self.monitor.take() {
            m.abort();
        }
    }
}
impl Entry {
    fn info(&self, name: &str) -> RunnerInfo {
        tools_info(
            name,
            &self.endpoint,
            self.mode,
            self.status.borrow().clone(),
            self.workspace.as_ref(),
            &self.remote,
        )
    }
}

fn tools_info(
    name: &str,
    endpoint: &str,
    mode: RemoteMode,
    status: RunnerStatus,
    workspace: Option<&PathBuf>,
    remote: &RemoteRunner,
) -> RunnerInfo {
    let tools = remote.tools_snapshot();
    RunnerInfo {
        name: name.into(),
        endpoint: endpoint.into(),
        mode,
        status,
        workspace: workspace.cloned().or_else(|| {
            tools
                .as_ref()
                .and_then(|t| t.workspace().map(PathBuf::from))
        }),
        tool_count: tools.map_or(0, |t| t.iter().count()),
        protocol: RunnerProtocol::Tools,
    }
}

enum Refusal {
    Revoked,
    Duplicate,
    Failed(AttachmentError),
}

impl PoolInner {
    fn commit<R>(&self, mut change: impl FnMut(&mut PoolState) -> (R, Vec<RunnerEvent>)) -> R {
        let (out, rev, evs) = self.state.update(|s| {
            s.revision += 1;
            let (out, evs) = change(s);
            (out, s.revision, evs)
        });
        self.publish(rev, evs);
        out
    }
    fn try_commit<R, E>(
        &self,
        mut change: impl FnMut(&mut PoolState) -> Result<(R, Vec<RunnerEvent>), E>,
    ) -> Result<R, E> {
        let (out, rev, evs) = self.state.modify(|s| {
            let (out, evs) = change(s)?;
            s.revision += 1;
            Ok((out, s.revision, evs))
        })?;
        self.publish(rev, evs);
        Ok(out)
    }
    fn publish(&self, revision: u64, events: Vec<RunnerEvent>) {
        self.events.publish(revision, events, |events| {
            if events.is_empty() {
                return;
            }
            let mut stale = false;
            for sub in self.subscribers.get().iter() {
                for ev in &events {
                    stale |= sub.send(ev.clone()).is_err();
                }
            }
            if stale {
                self.subscribers.update(|s| s.retain(|tx| !tx.is_closed()));
            }
        });
    }
    fn emit(&self, event: RunnerEvent) {
        self.commit(|_| ((), vec![event.clone()]));
    }

    fn update(&self, name: &str, status: RunnerStatus, identity: &Arc<()>) {
        let Some(entry) = self.state.read(|s| s.runners.get(name).cloned()) else {
            return;
        };
        if !Arc::ptr_eq(&entry.identity, identity)
            || !entry.active.load(Ordering::SeqCst)
            || *entry.status.borrow() == status
        {
            return;
        }
        entry.status.send_replace(status.clone());
        let info = entry.info(name);
        nanocode_trace::info!(target: T, runner = name, ?status, "runner status changed");
        let mut events = vec![RunnerEvent::StatusChanged { info }];
        if let RunnerStatus::Failed(error) = status {
            events.push(RunnerEvent::Failed {
                name: name.into(),
                error,
            });
        }
        self.commit(|_| ((), events.clone()));
    }

    fn insert_runner(
        self: &Arc<Self>,
        name: &str,
        remote: RemoteRunner,
        endpoint: String,
        mode: RemoteMode,
        workspace: Option<PathBuf>,
        connection: Option<RunnerConnection>,
        admissible: impl Fn(&PoolState) -> Result<(), AttachmentError>,
    ) -> Result<(Arc<Entry>, Arc<Signal>, Arc<()>), AttachmentError> {
        let status = watch::channel(RunnerStatus::Connecting).0;
        let cancel = Arc::new(Signal::new());
        let identity = Arc::new(());
        let mon = monitor(
            Arc::downgrade(self),
            name.to_owned(),
            remote.clone(),
            identity.clone(),
        );
        let entry = Arc::new(Entry {
            remote,
            endpoint,
            mode,
            status,
            connection: Slot::new(connection),
            cancel: cancel.clone(),
            monitor: Slot::new(Some(mon)),
            identity: identity.clone(),
            active: AtomicBool::new(true),
            workspace,
        });
        let info = entry.info(name);
        if let Err(e) = self.try_commit(|s| {
            admissible(s)?;
            s.runners.insert(name.to_owned(), Arc::clone(&entry));
            Ok::<_, AttachmentError>(((), vec![RunnerEvent::StatusChanged { info: info.clone() }]))
        }) {
            if let Some(m) = entry.monitor.take() {
                m.abort();
            }
            return Err(e);
        }
        Ok((entry, cancel, identity))
    }
}

impl RunnerPool {
    pub fn new() -> Self {
        Self::default()
    }
    pub const fn with_model_management(mut self, enabled: bool) -> Self {
        self.model_management = enabled;
        self
    }
    pub const fn model_management_enabled(&self) -> bool {
        self.model_management
    }
    pub fn code_mode_executors(&self) -> CodeModeExecutors {
        self.inner.code_mode.clone()
    }
    pub fn report_failure(&self, name: impl Into<String>, failure: impl Into<String>) {
        self.inner.emit(RunnerEvent::Failed {
            name: name.into(),
            error: failure.into(),
        });
    }
    pub fn servers(&self) -> Vec<RunnerServer> {
        self.inner.state.read(|s| {
            s.servers
                .iter()
                .filter(|srv| !srv.cancel.is_fired())
                .map(|inner| RunnerServer {
                    inner: inner.clone(),
                })
                .collect()
        })
    }
    pub fn start(&self, config: Runner) -> Result<RunnerHandle, AttachmentError> {
        let name = config.name.clone();
        let res = self.start_inner(config, None);
        if let Err(e) = &res {
            self.report_failure(name, e.to_string());
        }
        res
    }

    fn start_inner(
        &self,
        config: Runner,
        initial: Option<(DialedSocket, String)>,
    ) -> Result<RunnerHandle, AttachmentError> {
        config.validate()?;
        nanocode_platform::Handle::try_current().map_err(transport_err)?;
        super::install_default_rustls_crypto_provider();
        let target = AttachmentTarget::new(&config.endpoint, config.token)?;
        let mut remote = RemoteRunner::new(&config.name)?;
        if let Some(t) = config.timeout {
            remote = remote.with_call_timeout(t)?;
        }
        let admissible = |s: &PoolState| {
            validate_registration(s, &config.name, config.mode)?;
            if config.mode == RemoteMode::Replace
                && s.servers
                    .iter()
                    .any(|srv| srv.mode == RemoteMode::Replace && !srv.cancel.is_fired())
            {
                return Err(catalog_err("a replacement listener is already configured"));
            }
            Ok(())
        };
        self.inner.state.read(admissible)?;
        let connection = remote.connect_established(target, initial)?;
        let (entry, _, identity) = self.inner.insert_runner(
            &config.name,
            remote.clone(),
            config.endpoint.clone(),
            config.mode,
            config.workspace.clone(),
            Some(connection),
            admissible,
        )?;
        Ok(RunnerHandle {
            pool: self.clone(),
            name: config.name,
            endpoint: config.endpoint,
            mode: config.mode,
            workspace: config.workspace,
            kind: HandleKind::Tools(remote),
            identity,
            status: entry.status.subscribe(),
        })
    }

    #[must_use]
    pub fn awaiting_replacement(&self) -> bool {
        self.inner.code_mode.awaiting_replacement()
    }
    pub async fn replacement_hand(
        &self,
    ) -> Option<(String, Option<nanocode_code_mode::remote::HandDescription>)> {
        self.inner
            .code_mode
            .replacement()
            .await
            .map(|(n, h)| (n.to_string(), h.describe()))
    }
    pub fn keep_connected(&self, config: Runner) -> Result<Started, AttachmentError> {
        config.validate()?;
        if config.mode == RemoteMode::Replace {
            self.inner.code_mode.await_replacement(true);
        }
        nanocode_platform::Handle::try_current().map_err(transport_err)?;
        let (receipt, started) = watch::channel(None);
        nanocode_platform::spawn_task(supervise(Arc::downgrade(&self.inner), config, receipt));
        Ok(started)
    }
    pub fn connect<'call>(
        &'call self,
        config: Runner,
    ) -> BoxFuture<'call, Result<RunnerHandle, AttachmentError>> {
        Box::pin(async move {
            let name = config.name.clone();
            let res = self.connect_detected(config).await;
            if let Err(e) = &res {
                self.report_failure(name, e.to_string());
            }
            res
        })
    }

    async fn connect_detected(&self, config: Runner) -> Result<RunnerHandle, AttachmentError> {
        config.validate()?;
        nanocode_platform::Handle::try_current().map_err(transport_err)?;
        super::install_default_rustls_crypto_provider();
        self.inner
            .state
            .read(|s| validate_registration(s, &config.name, config.mode))?;
        let target = AttachmentTarget::new(&config.endpoint, config.token.clone())?;
        let (socket, first, decoder) = dial(&target, &config.name).await?;
        if code_mode_catalog(&first) {
            let transport = SocketTransport::established(
                socket,
                first,
                decoder,
                SocketPolicy::runner(),
                config.timeout,
            )
            .await
            .map_err(catalog_err)?;
            let name = match transport.name() {
                Some(adv) if !config.named => {
                    self.inner
                        .state
                        .read(|s| validate_registration(s, adv, config.mode))?;
                    adv.to_owned()
                }
                _ => config.name.clone(),
            };
            let redial = Runner {
                name: name.clone(),
                named: true,
                ..config.clone()
            };
            return self.register_executor(
                name,
                config.endpoint,
                config.mode,
                config.workspace,
                transport,
                false,
                Some(redial),
            );
        }
        let timeout = config.timeout;
        let handle = self.start_inner(config, Some((socket, first)))?;
        let wait = handle.ready();
        let res = match timeout {
            Some(t) => nanocode_platform::timeout(t, wait)
                .await
                .map_err(transport_err)
                .and_then(|r| r),
            None => wait.await,
        };
        if let Err(e) = res {
            handle.disconnect().await?;
            return Err(e);
        }
        Ok(handle)
    }

    #[allow(clippy::too_many_arguments)]
    fn register_executor(
        &self,
        name: String,
        endpoint: String,
        mode: RemoteMode,
        workspace: Option<PathBuf>,
        transport: SocketTransport,
        reconnect: bool,
        config: Option<Runner>,
    ) -> Result<RunnerHandle, AttachmentError> {
        RemoteRunner::new(&name)?;
        let workspace = workspace.or_else(|| transport.workspace().map(PathBuf::from));
        let tool_count = transport.definitions().len();
        let runtime_id = transport.runtime_id().map(Box::<str>::from);
        let closed = transport.closed();
        let shutdown = transport.shutdown_handle();
        let host: Arc<dyn CodeModeHost> = Arc::new(transport.into_host());
        let identity = Arc::new(());
        let status = watch::channel(RunnerStatus::Ready).0;
        let handle = RunnerHandle {
            pool: self.clone(),
            name: name.clone(),
            endpoint: endpoint.clone(),
            mode,
            workspace: workspace.clone(),
            kind: HandleKind::CodeMode { tool_count },
            identity: identity.clone(),
            status: status.subscribe(),
        };
        let mon = executor_monitor(
            Arc::downgrade(&self.inner),
            name.clone(),
            identity.clone(),
            Arc::clone(&host),
            closed.clone(),
        );
        let entry = Arc::new(ExecutorEntry {
            config,
            endpoint,
            mode,
            status,
            workspace,
            tool_count,
            identity,
            runtime_id: runtime_id.clone(),
            shutdown: shutdown.clone(),
            closed,
            host: Arc::clone(&host),
            monitor: Slot::new(Some(mon)),
        });
        let reg = self.inner.state.modify(|s| {
            if s.closed {
                return Err(Refusal::Failed(AttachmentError::Closed));
            }
            if reconnect {
                if let Some(rt) = &runtime_id
                    && s.revocations.contains(&(name.clone(), rt.clone()))
                {
                    return Err(Refusal::Revoked);
                }
            } else {
                s.revocations.retain(|(r, _)| *r != name);
            }
            let dup = s
                .runners
                .get(&name)
                .is_some_and(|e| e.active.load(Ordering::SeqCst))
                || s.executors.get(&name).is_some_and(|e| {
                    *e.status.borrow() == RunnerStatus::Ready
                        && !(reconnect && runtime_id.is_some() && e.runtime_id == runtime_id)
                });
            if dup {
                return Err(Refusal::Duplicate);
            }
            if mode == RemoteMode::Replace
                && self
                    .inner
                    .code_mode
                    .default_executor()
                    .is_some_and(|c| *c != *name)
            {
                return Err(Refusal::Failed(catalog_err(
                    "a replacement Code Mode executor is already configured",
                )));
            }
            s.revision += 1;
            s.executors.insert(name.clone(), Arc::clone(&entry));
            Ok(s.revision)
        });
        let revision = match reg {
            Ok(r) => r,
            Err(refusal) => {
                if let Some(m) = entry.monitor.take() {
                    m.abort();
                }
                return Err(match refusal {
                    Refusal::Revoked => {
                        shutdown.revoke();
                        AttachmentError::Fenced(driver::ATTACHMENT_REVOKED_REASON.into())
                    }
                    Refusal::Duplicate => {
                        if reconnect {
                            shutdown.reject(DUPLICATE_EXECUTOR);
                        }
                        catalog_err(format!("runner `{name}` is already registered"))
                    }
                    Refusal::Failed(e) => e,
                });
            }
        };
        self.inner.publish(revision, Vec::new());
        self.inner
            .code_mode
            .insert(name.as_str(), Arc::clone(&host));
        if mode == RemoteMode::Replace {
            self.inner
                .code_mode
                .set_default(Some(Arc::from(name.as_str())));
        }
        let current = self
            .inner
            .state
            .read(|s| s.executors.get(&name).map(|e| Arc::clone(&e.host)));
        if !current.as_ref().is_some_and(|c| Arc::ptr_eq(c, &host)) {
            if self.inner.code_mode.remove_host(&name, &host)
                && let Some(c) = current.clone()
            {
                self.inner.code_mode.insert(name.as_str(), c);
            }
            if current.is_none() && mode == RemoteMode::Replace {
                self.inner.code_mode.clear_selections(&name);
            }
            return Ok(handle);
        }
        let info = entry.info(&name);
        nanocode_trace::info!(target: T, runner = name, "Code Mode executor registered");
        self.inner.emit(RunnerEvent::StatusChanged { info });
        Ok(handle)
    }

    pub fn connected_hands(&self) -> Vec<RunnerSpec> {
        self.inner.state.read(|s| {
            s.executors
                .values()
                .filter(|e| *e.status.borrow() == RunnerStatus::Ready)
                .filter_map(|e| e.config.as_ref().map(Runner::spec))
                .collect()
        })
    }
    pub fn list(&self) -> Vec<RunnerInfo> {
        let s = self.inner.state.get();
        let mut out: Vec<_> = s
            .runners
            .iter()
            .map(|(n, e)| e.info(n))
            .chain(s.executors.iter().map(|(n, e)| e.info(n)))
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }
    pub fn subscribe(&self) -> mpsc::UnboundedReceiver<RunnerEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.inner.subscribers.update(|s| s.push(tx.clone()));
        rx
    }
    pub fn disconnect<'call>(
        &'call self,
        name: &'call str,
    ) -> BoxFuture<'call, Result<(), AttachmentError>> {
        Box::pin(async move { self.disconnect_entry(name, None).await })
    }

    async fn disconnect_entry(
        &self,
        name: &str,
        identity: Option<&Arc<()>>,
    ) -> Result<(), AttachmentError> {
        if let Some(mut closed) = self.disconnect_executor(name, identity, true)? {
            let _ = closed.wait_for(Option::is_some).await;
            return Ok(());
        }
        Self::wait_disconnected(self.begin_disconnect(name, identity)?).await
    }

    fn disconnect_executor(
        &self,
        name: &str,
        identity: Option<&Arc<()>>,
        revoke: bool,
    ) -> Result<Option<watch::Receiver<Option<String>>>, AttachmentError> {
        let entry = self.inner.try_commit(|s| {
            let Some(e) = s.executors.get(name) else {
                return Ok((None, Vec::new()));
            };
            if identity.is_some_and(|id| !Arc::ptr_eq(&e.identity, id)) {
                return Err(transport_err(format!(
                    "runner handle `{name}` is stale; the name belongs to a newer registration"
                )));
            }
            let Some(e) = s.executors.remove(name) else {
                return Ok((None, Vec::new()));
            };
            let mut info = e.info(name);
            info.status = RunnerStatus::Disconnected;
            if revoke && let Some(rt) = &e.runtime_id {
                s.revocations.insert((name.to_owned(), rt.clone()));
            }
            Ok((Some(e), vec![RunnerEvent::StatusChanged { info }]))
        })?;
        let Some(entry) = entry else { return Ok(None) };
        entry.status.send_replace(RunnerStatus::Disconnected);
        self.inner.code_mode.remove_host(name, &entry.host);
        self.inner.code_mode.clear_selections(name);
        if revoke {
            entry.shutdown.revoke();
        } else {
            entry.shutdown.close();
        }
        Ok(Some(entry.closed.clone()))
    }

    fn begin_disconnect(
        &self,
        name: &str,
        identity: Option<&Arc<()>>,
    ) -> Result<RemoteRunner, AttachmentError> {
        let entry = self.inner.try_commit(|s| {
            let e = s
                .runners
                .get(name)
                .cloned()
                .ok_or_else(|| transport_err(format!("runner `{name}` is not registered")))?;
            if identity.is_some_and(|id| !Arc::ptr_eq(&e.identity, id)) {
                return Err(transport_err(format!(
                    "runner handle `{name}` is stale; the name belongs to a newer registration"
                )));
            }
            e.active.store(false, Ordering::SeqCst);
            if let Some(rt) = e.remote.runtime_id() {
                s.revocations.insert((name.to_owned(), rt));
            }
            let mut info = e.info(name);
            info.status = RunnerStatus::Disconnected;
            Ok((e, vec![RunnerEvent::StatusChanged { info }]))
        })?;
        entry.cancel.fire();
        if let Some(m) = entry.monitor.take() {
            m.abort();
        }
        entry.connection.take();
        entry.status.send_replace(RunnerStatus::Disconnected);
        let remote = entry.remote.clone();
        remote.revoke();
        Ok(remote)
    }

    async fn wait_disconnected(remote: RemoteRunner) -> Result<(), AttachmentError> {
        remote
            .connection_status()
            .wait_for(|c| !c)
            .await
            .map_err(transport_err)?;
        Ok(())
    }

    pub fn shutdown<'call>(&'call self) -> BoxFuture<'call, Result<(), AttachmentError>> {
        Box::pin(async move {
            let (names, executors, servers) = self.inner.commit(|s| {
                s.closed = true;
                (
                    (
                        s.runners.keys().cloned().collect::<Vec<_>>(),
                        s.executors.keys().cloned().collect::<Vec<_>>(),
                        std::mem::take(&mut s.servers),
                    ),
                    Vec::new(),
                )
            });
            for srv in &servers {
                srv.cancel.fire();
            }
            let closed_list: Vec<_> = executors
                .iter()
                .map(|n| self.disconnect_executor(n, None, false))
                .collect::<Result<_, _>>()?;
            let remotes: Vec<_> = names
                .into_iter()
                .map(|n| self.begin_disconnect(&n, None))
                .collect::<Result<_, _>>()?;
            for mut closed in closed_list.into_iter().flatten() {
                let _ = closed.wait_for(Option::is_some).await;
            }
            for remote in remotes {
                Self::wait_disconnected(remote).await?;
            }
            for inner in servers {
                RunnerServer { inner }.stop().await?;
            }
            self.inner.subscribers.set(Vec::new());
            Ok(())
        })
    }

    pub(crate) fn catalog_revision(&self) -> Option<u64> {
        self.inner
            .state
            .read(|s| (s.runners.is_empty() && s.executors.is_empty()).then_some(s.revision))
    }
    pub(crate) fn routes(&self) -> Vec<Route> {
        self.inner.state.read(|s| {
            s.runners
                .values()
                .filter(|e| e.active.load(Ordering::SeqCst) && e.remote.is_connected())
                .filter_map(|e| {
                    let tools = e.remote.tools_snapshot()?;
                    let workspace = e
                        .workspace
                        .clone()
                        .or_else(|| tools.workspace().map(PathBuf::from))?;
                    Some(Route {
                        workspace,
                        tools,
                        mode: e.mode,
                    })
                })
                .collect()
        })
    }
    pub(crate) fn reserved_mounts(&self) -> Vec<String> {
        self.inner
            .state
            .read(|s| s.runners.keys().cloned().collect())
    }
    pub(crate) fn replacement(&self) -> Option<String> {
        let s = self.inner.state.get();
        s.runners
            .iter()
            .find(|(_, e)| e.mode == RemoteMode::Replace)
            .map(|(n, _)| n.clone())
            .or_else(|| {
                s.servers
                    .iter()
                    .any(|srv| srv.mode == RemoteMode::Replace && !srv.cancel.is_fired())
                    .then(|| "incoming replacement runner".into())
            })
    }

    pub fn listen<'call>(
        &'call self,
        config: RunnerServerConfig,
    ) -> BoxFuture<'call, Result<RunnerServer, AttachmentError>> {
        Box::pin(async move {
            super::install_default_rustls_crypto_provider();
            config.validate()?;
            let supplied = config.token.is_some();
            let token = match config.token {
                Some(t) => t,
                None => {
                    let mut bytes = [0u8; 32];
                    nanocode_platform::fill_random(&mut bytes).map_err(transport_err)?;
                    bytes.iter().map(|b| format!("{b:02x}")).collect()
                }
            };
            let listener = TcpListener::bind(&config.address)
                .await
                .map_err(transport_err)?;
            let addr = listener.local_addr().map_err(transport_err)?;
            if !addr.ip().is_loopback() {
                return Err(transport_err(
                    "plaintext runner listeners require a loopback address; use a TLS proxy for remote access",
                ));
            }
            let endpoint = format!("ws://{addr}/");
            let cancel = Arc::new(Signal::new());
            let admissible = |s: &PoolState| {
                if s.closed {
                    return Err(AttachmentError::Closed);
                }
                if config.mode == RemoteMode::Replace
                    && (s.runners.values().any(|e| e.mode == RemoteMode::Replace)
                        || s.servers
                            .iter()
                            .any(|srv| srv.mode == RemoteMode::Replace && !srv.cancel.is_fired()))
                {
                    return Err(catalog_err(
                        "a replacement runner or listener is already configured",
                    ));
                }
                Ok(())
            };
            self.inner.state.read(admissible)?;
            let task = nanocode_platform::spawn_task(accept(
                listener,
                Arc::downgrade(&self.inner),
                token.clone(),
                endpoint.clone(),
                config.timeout,
                config.mode,
                config.workspace.clone(),
                cancel.clone(),
            ));
            let inner = Arc::new(ServerInner {
                endpoint,
                address: addr.to_string(),
                token,
                supplied,
                timeout: config.timeout,
                session: config.session,
                cancel,
                task: Slot::new(Some(task)),
                pool: Arc::downgrade(&self.inner),
                mode: config.mode,
            });
            self.inner.try_commit(|s| {
                admissible(s)?;
                s.servers.push(Arc::clone(&inner));
                Ok::<_, AttachmentError>(((), Vec::new()))
            })?;
            if config.mode == RemoteMode::Replace {
                self.inner.code_mode.await_replacement(true);
            }
            Ok(RunnerServer { inner })
        })
    }
}

fn validate_registration(
    s: &PoolState,
    name: &str,
    mode: RemoteMode,
) -> Result<(), AttachmentError> {
    if s.closed {
        return Err(AttachmentError::Closed);
    }
    if s.runners
        .get(name)
        .is_some_and(|e| e.active.load(Ordering::SeqCst))
        || s.executors
            .get(name)
            .is_some_and(|e| *e.status.borrow() == RunnerStatus::Ready)
    {
        return Err(catalog_err(format!(
            "runner `{name}` is already registered"
        )));
    }
    if mode == RemoteMode::Replace
        && s.runners
            .iter()
            .any(|(n, e)| n != name && e.mode == RemoteMode::Replace)
    {
        return Err(catalog_err("a replacement runner is already configured"));
    }
    Ok(())
}

async fn supervise(
    pool: Weak<PoolInner>,
    config: Runner,
    receipt: watch::Sender<Option<Result<(), AttachmentError>>>,
) {
    let (mut backoff, mut reported, began, mut connected) = (
        driver::INITIAL_TRANSPORT_BACKOFF,
        false,
        nanocode_platform::now(),
        false,
    );
    let started = |outcome| {
        if receipt.borrow().is_none() {
            receipt.send_replace(Some(outcome));
        }
    };
    loop {
        let Some(inner) = pool.upgrade() else { return };
        let pool_handle = RunnerPool {
            inner,
            model_management: true,
        };
        match pool_handle.connect_detected(config.clone()).await {
            Ok(handle) => {
                started(Ok(()));
                connected = true;
                backoff = driver::INITIAL_TRANSPORT_BACKOFF;
                reported = false;
                let HandleKind::CodeMode { .. } = handle.kind else {
                    return;
                };
                let (name, identity, mut status) = (
                    handle.name.clone(),
                    handle.identity.clone(),
                    handle.subscribe(),
                );
                drop((handle, pool_handle));
                if status
                    .wait_for(|s| matches!(s, RunnerStatus::Disconnected | RunnerStatus::Failed(_)))
                    .await
                    .is_err()
                {
                    return;
                }
                let Some(inner) = pool.upgrade() else { return };
                if !inner.state.read(|s| {
                    s.executors
                        .get(&name)
                        .is_some_and(|e| Arc::ptr_eq(&e.identity, &identity))
                }) {
                    return;
                }
            }
            Err(failure @ (AttachmentError::Transport(_) | AttachmentError::Timeout { .. })) => {
                let remaining = match config.connect_within {
                    Some(limit) if !connected => {
                        let spent = nanocode_platform::now().duration_since(began);
                        if spent >= limit {
                            let failure = transport_err(format!(
                                "runner did not connect within {} ms: {failure}",
                                limit.as_millis()
                            ));
                            pool_handle.report_failure(config.name.clone(), failure.to_string());
                            if config.mode == RemoteMode::Replace {
                                pool_handle.inner.code_mode.await_replacement(false);
                            }
                            started(Err(failure));
                            return;
                        }
                        Some(limit - spent)
                    }
                    _ => None,
                };
                let delay = reconnect_delay(&mut backoff);
                let delay = remaining.map_or(delay, |r| delay.min(r));
                let delay_ms = delay.as_millis();
                nanocode_trace::warn!(target: T, runner = config.name, error = %failure, reconnect_delay_ms = delay_ms, "runner connection attempt failed");
                if !reported {
                    pool_handle.report_failure(
                        config.name.clone(),
                        format!("{failure}. Retrying in {delay_ms} ms"),
                    );
                    reported = true;
                }
                if remaining.is_none() {
                    started(Ok(()));
                }
                drop(pool_handle);
                nanocode_platform::sleep(delay).await;
            }
            Err(failure) => {
                pool_handle.report_failure(config.name.clone(), failure.to_string());
                if config.mode == RemoteMode::Replace {
                    pool_handle.inner.code_mode.await_replacement(false);
                }
                started(Err(failure));
                return;
            }
        }
    }
}

fn executor_monitor(
    pool: Weak<PoolInner>,
    name: String,
    identity: Arc<()>,
    host: Arc<dyn CodeModeHost>,
    mut closed: watch::Receiver<Option<String>>,
) -> AbortHandle {
    nanocode_platform::spawn_task(async move {
        let reason = closed.wait_for(Option::is_some).await.map_or_else(
            |_| crate::remote::LOCAL_CLOSED.to_owned(),
            |r| r.clone().unwrap_or_default(),
        );
        let Some(pool) = pool.upgrade() else { return };
        pool.code_mode.remove_host(&name, &host);
        let Some(entry) = pool.state.read(|s| s.executors.get(&name).cloned()) else {
            return;
        };
        if !Arc::ptr_eq(&entry.identity, &identity) {
            return;
        }
        let status = if matches!(
            reason.as_str(),
            crate::remote::PEER_CLOSED | crate::remote::LOCAL_CLOSED
        ) {
            RunnerStatus::Disconnected
        } else {
            RunnerStatus::Failed(reason)
        };
        nanocode_trace::info!(target: T, runner = name, ?status, "Code Mode executor closed");
        entry.status.send_replace(status);
        pool.emit(RunnerEvent::StatusChanged {
            info: entry.info(&name),
        });
    })
    .abort_handle()
}

async fn dial(
    target: &AttachmentTarget,
    name: &str,
) -> Result<(DialedSocket, String, Option<WireDecoder>), AttachmentError> {
    let req = build_ws_request(target.endpoint().as_str(), target.bearer(), true)?;
    let connector = driver::tls_connector(&req)
        .await
        .map_err(|e| transport_err(format!("preparing TLS for runner WebSocket: {e}")))?;
    let (mut socket, response) = nanocode_platform::timeout(
        driver::HANDSHAKE_TIMEOUT,
        nanocode_websocket::connect_async_tls_with_config(req, None, true, connector),
    )
    .await
    .map_err(websocket_upgrade_error)?
    .map_err(dial_upgrade_error)?;
    let mut decoder = (negotiate_wire(
        response
            .headers()
            .get(WIRE_HEADER)
            .and_then(|v| v.to_str().ok()),
    ) == Some(WIRE_ZSTD_STREAM))
    .then(|| WireDecoder::new(SocketPolicy::runner().max_frame_bytes));
    nanocode_trace::debug!(target: T, runner = name, "waiting for runner catalog after WebSocket upgrade");
    let first = wait_for_catalog(&mut socket, decoder.as_mut()).await?;
    Ok((socket, first, decoder))
}

async fn wait_for_catalog<S: nanocode_io::AsyncRead + nanocode_io::AsyncWrite + Unpin>(
    socket: &mut nanocode_websocket::WebSocketStream<S>,
    mut decoder: Option<&mut WireDecoder>,
) -> Result<String, AttachmentError> {
    nanocode_platform::timeout(driver::HANDSHAKE_TIMEOUT, async {
        while let Some(msg) = socket.next().await {
            match msg.map_err(catalog_wait_error)? {
                Message::Text(text) if decoder.is_none() => return Ok(text.to_string()),
                Message::Binary(bytes) if decoder.is_some() => {
                    if let Some(first) = decoder
                        .as_mut()
                        .expect("decoder present")
                        .decode(&bytes)
                        .map_err(catalog_wait_error)?
                        .into_iter()
                        .next()
                    {
                        return Ok(first);
                    }
                }
                Message::Binary(_) | Message::Text(_) => {
                    return Err(catalog_wait_error("runner sent unexpected frame type"));
                }
                Message::Close(Some(f)) => {
                    return Err(transport_err(format!(
                        "runner closed before publishing its catalog (WebSocket close code {})",
                        f.code
                    )));
                }
                Message::Close(None) => break,
                _ => {}
            }
        }
        Err(transport_err("runner closed before publishing its catalog"))
    })
    .await
    .map_err(catalog_wait_error)?
}

fn code_mode_catalog(first: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(first).is_ok_and(|f| {
        f.get("type").and_then(serde_json::Value::as_str) == Some("catalog")
            && f.get("definitions").is_some()
    })
}

fn monitor(
    pool: Weak<PoolInner>,
    name: String,
    remote: RemoteRunner,
    identity: Arc<()>,
) -> AbortHandle {
    nanocode_platform::spawn_task(async move {
        let (mut connected, mut failure) = (remote.connection_status(), remote.failure_status());
        loop {
            let status = if let Some(e) = failure.borrow().clone() {
                RunnerStatus::Failed(e.to_string())
            } else if *connected.borrow() {
                RunnerStatus::Ready
            } else {
                RunnerStatus::Disconnected
            };
            let Some(pool) = pool.upgrade() else { return };
            if status != RunnerStatus::Disconnected || remote.tools_snapshot().is_some() {
                pool.update(&name, status, &identity);
            }
            drop(pool);
            nanocode_sync::select! {
                res = connected.changed() => if res.is_err() { return },
                res = failure.changed() => if res.is_err() { return },
            }
        }
    })
    .abort_handle()
}

#[derive(Clone)]
pub struct RunnerHandle {
    pool: RunnerPool,
    name: String,
    endpoint: String,
    mode: RemoteMode,
    workspace: Option<PathBuf>,
    kind: HandleKind,
    identity: Arc<()>,
    status: watch::Receiver<RunnerStatus>,
}

#[derive(Clone)]
enum HandleKind {
    Tools(RemoteRunner),
    CodeMode { tool_count: usize },
}

impl RunnerHandle {
    pub fn info(&self) -> RunnerInfo {
        match &self.kind {
            HandleKind::Tools(remote) => tools_info(
                &self.name,
                &self.endpoint,
                self.mode,
                self.status(),
                self.workspace.as_ref(),
                remote,
            ),
            HandleKind::CodeMode { tool_count } => RunnerInfo {
                name: self.name.clone(),
                endpoint: self.endpoint.clone(),
                mode: self.mode,
                status: self.status(),
                workspace: self.workspace.clone(),
                tool_count: *tool_count,
                protocol: RunnerProtocol::CodeMode,
            },
        }
    }
    pub fn status(&self) -> RunnerStatus {
        self.status.borrow().clone()
    }
    pub fn subscribe(&self) -> watch::Receiver<RunnerStatus> {
        self.status.clone()
    }
    pub fn disconnect<'call>(&'call self) -> BoxFuture<'call, Result<(), AttachmentError>> {
        Box::pin(async move {
            self.pool
                .disconnect_entry(&self.name, Some(&self.identity))
                .await
        })
    }
    async fn ready(&self) -> Result<(), AttachmentError> {
        let mut status = self.subscribe();
        loop {
            match status.borrow().clone() {
                RunnerStatus::Ready => return Ok(()),
                RunnerStatus::Failed(reason) => {
                    let failure = match &self.kind {
                        HandleKind::Tools(r) => r.failure_status().borrow().clone(),
                        HandleKind::CodeMode { .. } => None,
                    };
                    return Err(failure.unwrap_or_else(|| transport_err(reason)));
                }
                RunnerStatus::Disconnected => return Err(AttachmentError::Closed),
                RunnerStatus::Connecting => {}
            }
            status.changed().await.map_err(transport_err)?;
        }
    }
}

impl fmt::Debug for RunnerHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.info().fmt(f)
    }
}

#[derive(Clone)]
pub struct RunnerServer {
    inner: Arc<ServerInner>,
}

struct ServerInner {
    endpoint: String,
    address: String,
    token: String,
    supplied: bool,
    timeout: Option<Duration>,
    session: Option<String>,
    cancel: Arc<Signal>,
    task: Slot<JoinHandle<()>>,
    pool: Weak<PoolInner>,
    mode: RemoteMode,
}
impl Drop for ServerInner {
    fn drop(&mut self) {
        self.cancel.fire();
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }
}

impl RunnerServer {
    pub fn endpoint(&self) -> &str {
        &self.inner.endpoint
    }
    pub fn token(&self) -> &str {
        &self.inner.token
    }
    pub fn token_supplied(&self) -> bool {
        self.inner.supplied
    }
    pub fn address(&self) -> &str {
        &self.inner.address
    }
    pub fn mode(&self) -> RemoteMode {
        self.inner.mode
    }
    pub fn call_timeout(&self) -> Option<Duration> {
        self.inner.timeout
    }
    pub fn session(&self) -> Option<&str> {
        self.inner.session.as_deref()
    }
    pub fn stop<'call>(&'call self) -> BoxFuture<'call, Result<(), AttachmentError>> {
        Box::pin(async move {
            self.inner.cancel.fire();
            if let Some(t) = self.inner.task.take() {
                t.await.map_err(transport_err)?;
            }
            if let Some(inner) = self.inner.pool.upgrade() {
                if self.inner.mode == RemoteMode::Replace {
                    inner.code_mode.await_replacement(false);
                }
                let pool = RunnerPool {
                    inner,
                    model_management: true,
                };
                let names: Vec<_> = pool
                    .list()
                    .into_iter()
                    .filter(|i| i.endpoint == self.endpoint())
                    .map(|i| i.name)
                    .collect();
                for name in names {
                    pool.disconnect(&name).await?;
                }
            }
            Ok(())
        })
    }
}

impl fmt::Debug for RunnerServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunnerServer")
            .field("endpoint", &self.endpoint())
            .finish_non_exhaustive()
    }
}

#[allow(clippy::too_many_arguments)]
async fn accept(
    listener: TcpListener,
    pool: Weak<PoolInner>,
    token: String,
    endpoint: String,
    timeout: Option<Duration>,
    mode: RemoteMode,
    workspace: Option<PathBuf>,
    cancel: Arc<Signal>,
) {
    let mut conns = JoinSet::new();
    loop {
        nanocode_sync::select! {
            _ = cancel.wait() => { conns.shutdown().await; return }
            Some(_) = conns.join_next(), if !conns.is_empty() => {}
            accepted = listener.accept() => match accepted {
                Ok((socket, peer)) => {
                    let (pool, token, endpoint, workspace) = (pool.clone(), token.clone(), endpoint.clone(), workspace.clone());
                    nanocode_platform::spawn_joined(&mut conns, async move {
                        if let Err(error) = incoming(socket, pool.clone(), token, endpoint, timeout, mode, workspace).await {
                            nanocode_trace::warn!(target: T, %peer, %error, "runner listener connection failed");
                            if let Some(p) = pool.upgrade() { p.emit(RunnerEvent::Failed { name: String::new(), error: error.to_string() }); }
                        }
                    });
                }
                Err(error) => { nanocode_trace::warn!(target: T, %error, "runner listener accept failed"); return }
            },
        }
    }
}

async fn incoming(
    stream: TcpStream,
    pool: Weak<PoolInner>,
    token: String,
    endpoint: String,
    timeout: Option<Duration>,
    mode: RemoteMode,
    workspace: Option<PathBuf>,
) -> Result<(), AttachmentError> {
    let refused = AtomicBool::new(false);
    let compressed = AtomicBool::new(false);
    let auth = |req: &Request, mut res: Response| {
        let (bearer, protocol) = extract_bearer_auth(req.headers());
        if protocol.is_some() {
            res.headers_mut().insert(
                header::SEC_WEBSOCKET_PROTOCOL,
                HeaderValue::from_static("bearer"),
            );
        }
        if bearer.or(protocol) == Some(token.as_str()) {
            if negotiate_wire(req.headers().get(WIRE_HEADER).and_then(|v| v.to_str().ok()))
                == Some(WIRE_ZSTD_STREAM)
            {
                res.headers_mut()
                    .insert(WIRE_HEADER, HeaderValue::from_static(WIRE_ZSTD_STREAM));
                compressed.store(true, Ordering::Relaxed);
            }
            Ok(res)
        } else if bearer.is_none() && protocol.is_some() {
            refused.store(true, Ordering::Relaxed);
            Ok(res)
        } else {
            let mut rej = ErrorResponse::new(Some("invalid runner credential".into()));
            *rej.status_mut() = StatusCode::UNAUTHORIZED;
            Err(rej)
        }
    };
    let mut socket = nanocode_platform::timeout(
        driver::HANDSHAKE_TIMEOUT,
        nanocode_websocket::accept_hdr_async(stream, auth),
    )
    .await
    .map_err(websocket_upgrade_error)?
    .map_err(|e| match &e {
        nanocode_websocket::Error::Http(r) if r.status() == StatusCode::UNAUTHORIZED => {
            transport_err(format!("runner authentication failed: {e}"))
        }
        _ => websocket_upgrade_error(e),
    })?;
    if refused.load(Ordering::Relaxed) {
        let close = CloseFrame {
            code: CloseCode::Policy,
            reason: "invalid runner credential".into(),
        };
        let _ =
            nanocode_platform::timeout(driver::HANDSHAKE_TIMEOUT, socket.close(Some(close))).await;
        return Err(AttachmentError::Authentication(
            format!(
                "invalid runner credential (WebSocket close code {})",
                CloseCode::Policy
            )
            .into(),
        ));
    }
    let mut decoder = compressed
        .load(Ordering::Relaxed)
        .then(|| WireDecoder::new(SocketPolicy::runner().max_frame_bytes));
    let first = wait_for_catalog(&mut socket, decoder.as_mut()).await?;
    if code_mode_catalog(&first) {
        let transport =
            SocketTransport::established(socket, first, decoder, SocketPolicy::runner(), timeout)
                .await
                .map_err(catalog_err)?;
        let name = transport.name().unwrap_or(UNNAMED_EXECUTOR).to_owned();
        let pool = RunnerPool {
            inner: pool.upgrade().ok_or(AttachmentError::Closed)?,
            model_management: true,
        };
        pool.register_executor(name, endpoint, mode, workspace, transport, true, None)?;
        return Ok(());
    }
    let mut frames = TextFrames(socket);
    let catalog: serde_json::Value = serde_json::from_str(&first).map_err(transport_err)?;
    if catalog.get("type").and_then(serde_json::Value::as_str) != Some("catalog") {
        return Err(catalog_err("runner must publish its catalog first"));
    }
    let name = catalog
        .pointer("/machines/0/id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| catalog_err("incoming runner catalog requires machines[0].id"))?
        .to_owned();
    let registration = (|| {
        let pool = pool.upgrade().ok_or(AttachmentError::Closed)?;
        let admissible = |s: &PoolState| {
            if catalog
                .get("runtime_id")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|rt| s.revocations.contains(&(name.clone(), rt.into())))
            {
                return Err(AttachmentError::Fenced(
                    driver::ATTACHMENT_REVOKED_REASON.into(),
                ));
            }
            validate_registration(s, &name, mode)
        };
        let existing = pool.state.read(|s| {
            admissible(s)?;
            Ok::<_, AttachmentError>(
                s.runners
                    .get(&name)
                    .filter(|e| !e.cancel.is_fired())
                    .map(|e| e.remote.clone()),
            )
        })?;
        let mut remote = match existing {
            Some(r) => r,
            None => RemoteRunner::new(&name)?,
        };
        if let Some(t) = timeout {
            remote = remote.with_call_timeout(t)?;
        }
        let (_, cancel, identity) = pool.insert_runner(
            &name,
            remote.clone(),
            endpoint,
            mode,
            workspace,
            None,
            admissible,
        )?;
        Ok::<_, AttachmentError>((remote, cancel, identity))
    })();
    let (remote, cancel, identity) = match registration {
        Ok(r) => r,
        Err(e) => {
            if e.is_revoked() {
                let _ = frames.0.close(Some(revoked_close())).await;
            }
            return Err(e);
        }
    };
    let (res, cancelled) = nanocode_sync::select! {
        _ = cancel.wait() => (Ok(()), true),
        res = remote.serve_catalog(first, &mut frames) => (res, false),
    };
    if cancelled {
        let _ = frames.0.close(Some(revoked_close())).await;
    }
    if let Some(pool) = pool.upgrade() {
        let st = match &res {
            Ok(()) => RunnerStatus::Disconnected,
            Err(e) => RunnerStatus::Failed(e.to_string()),
        };
        pool.update(&name, st, &identity);
        if let Some(e) = pool.state.read(|s| s.runners.get(&name).cloned())
            && Arc::ptr_eq(&e.identity, &identity)
        {
            e.active.store(false, Ordering::SeqCst);
        }
    }
    res
}

fn revoked_close() -> CloseFrame {
    CloseFrame {
        code: CloseCode::Policy,
        reason: driver::ATTACHMENT_REVOKED_REASON.into(),
    }
}
