use std::{
    collections::HashMap,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use nanocode_http::{
    StatusCode,
    header::{self, HeaderMap, HeaderValue},
    server::{Options, Reply, Request, serve},
    wire,
};
use nanocode_io::{AsyncRead, AsyncWrite, ReadBuf};
use nanocode_sync::{Atom, Duplex, FutureExt, SinkExt, Slot, StreamExt, mpsc, watch};
use nanocode_websocket::{
    CloseCode, CloseFrame, Message, WebSocketConfig, accept_hdr_async_with_config, server,
};
use serde_json::Value;

use super::{HandRequests, PendingRequest};
use crate::{
    Tool,
    embedded::{CodeModeExecution, CodeModeHostError, CodeModeObserver, HandCalls, HostFuture},
    remote::{
        CATALOG_HEADER, Carried, HAND_RESTARTED, MessageWriter, NOT_RECEIVED, PEER_CLOSED,
        REQUEST_IN_USE, RemoteBarrier, RemoteCatalog, RemoteCatalogs, RemoteClient, RemoteContext,
        RemoteDelivery, RemoteFrame, RemoteLedger, RemoteLink, RemoteOperation, RemoteReply,
        RemoteRequest, RemoteTransport, SocketMessage, WIRE_CHUNK_BYTES_MAX, WIRE_HEADER,
        WIRE_ZSTD_STREAM, WireDecoder, negotiate_wire, read_held_catalog, websocket,
    },
};

#[derive(Clone, Debug)]
pub struct AcceptorOptions {
    pub path: String,
    pub frame_bytes_max: usize,
    pub head_timeout: Duration,
    pub catalog_timeout: Duration,
    pub ping: Duration,
    pub heartbeat_timeout: Duration,
    pub operation_timeout: Option<Duration>,
    pub reconnect_grace: Duration,
    pub runtimes_max: usize,
    pub attaches_queued_max: usize,
}

pub struct Binding {
    pub key: String,
}

pub struct Refusal {
    pub status: StatusCode,
    pub body: String,
}

type Authorize = Box<dyn Fn(&str, &HeaderMap) -> Result<Binding, Refusal> + Send + Sync>;
type Admit = Box<dyn Fn(&str, &RemoteCatalog) -> Result<(), String> + Send + Sync>;
pub type ResolveKey = Arc<dyn Fn() -> HostFuture<'static, Option<String>> + Send + Sync>;

pub const NOT_CONNECTED: &str =
    "the session's hand has no live socket; the operation was not dispatched";
pub const STOPPED_UNATTACHED: &str =
    "the turn was stopped while its hand was not attached; the operation was not dispatched";
pub const NOT_RECORDED: &str = "no request was recorded for this call, so it was never dispatched";
pub const NOT_ANSWERED: &str =
    "the hand did not answer the recorded request; its outcome is unknown";

struct Changes {
    count: AtomicU64,
    sender: watch::Sender<u64>,
}
impl Changes {
    fn bump(&self) {
        self.sender
            .send_replace(self.count.fetch_add(1, Ordering::Relaxed) + 1);
    }
}

struct Wire {
    link: Box<dyn RemoteLink>,
    greeting: Slot<RemoteFrame>,
    ended: watch::Sender<bool>,
}
impl Wire {
    fn end(&self) {
        self.ended.send_replace(true);
    }
}

struct Redial {
    wire: watch::Sender<Option<Arc<Wire>>>,
    grace: Duration,
}

impl Redial {
    fn current(&self) -> Option<Arc<Wire>> {
        self.wire.borrow().clone()
    }

    fn swap(&self, next: Arc<Wire>) -> bool {
        let mut old = None;
        let swapped = self.wire.send_if_modified(|w| match w.as_mut() {
            Some(w) => {
                old = Some(std::mem::replace(w, Arc::clone(&next)));
                true
            }
            None => false,
        });
        if let Some(old) = old {
            old.end();
        }
        swapped
    }

    fn close(&self) {
        if let Some(w) = self.wire.send_replace(None) {
            w.end();
        }
    }

    fn give_up(&self, failed: &Arc<Wire>) -> bool {
        self.wire.send_if_modified(|w| {
            let same = w.as_ref().is_some_and(|w| Arc::ptr_eq(w, failed));
            if same {
                *w = None;
            }
            same
        })
    }

    async fn receive_loop<T>(
        &self,
        from_greeting: impl Fn(RemoteFrame, &Wire) -> Result<Vec<T>, CodeModeHostError>,
        poll_link: impl Fn(&Wire) -> HostFuture<'_, Result<Vec<T>, CodeModeHostError>>,
    ) -> Result<Vec<T>, CodeModeHostError> {
        loop {
            let Some(wire) = self.current() else {
                return Err(CodeModeHostError::new(PEER_CLOSED));
            };
            if let Some(g) = wire.greeting.take() {
                return from_greeting(g, &wire);
            }
            let mut ended = wire.ended.subscribe();
            let received = nanocode_sync::select! {
                r = poll_link(&wire) => r,
                _ = ended.wait_for(|e| *e) => Err(CodeModeHostError::new(PEER_CLOSED)),
            };
            let error = match received {
                Ok(frames) => return Ok(frames),
                Err(e) => e,
            };
            wire.end();
            let mut wires = self.wire.subscribe();
            let moved =
                |now: &Option<Arc<Wire>>| now.as_ref().is_none_or(|n| !Arc::ptr_eq(n, &wire));
            if !matches!(
                nanocode_platform::timeout(self.grace, wires.wait_for(moved)).await,
                Ok(Ok(_))
            ) && self.give_up(&wire)
            {
                return Err(error);
            }
        }
    }

    async fn send(
        &self,
        frames: Vec<(RemoteFrame, Option<String>)>,
        delivery: RemoteDelivery,
    ) -> Result<(), CodeModeHostError> {
        let Some(wire) = self.current() else {
            return Err(CodeModeHostError::unsent(PEER_CLOSED));
        };
        match wire.link.send_encoded(frames, delivery).await {
            Err(e) if !e.is_unsent() => {
                wire.end();
                Ok(())
            }
            sent => sent,
        }
    }
}

struct Shared {
    redial: Arc<Redial>,
    caches_local_tools: bool,
    tool_selection: bool,
}

impl RemoteLink for Shared {
    fn send(
        &self,
        frames: Vec<RemoteFrame>,
        delivery: RemoteDelivery,
    ) -> HostFuture<'_, Result<(), CodeModeHostError>> {
        Box::pin(
            self.redial
                .send(frames.into_iter().map(|f| (f, None)).collect(), delivery),
        )
    }
    fn send_encoded(
        &self,
        frames: Vec<(RemoteFrame, Option<String>)>,
        delivery: RemoteDelivery,
    ) -> HostFuture<'_, Result<(), CodeModeHostError>> {
        Box::pin(self.redial.send(frames, delivery))
    }
    fn receive(&self) -> HostFuture<'_, Result<Vec<RemoteFrame>, CodeModeHostError>> {
        Box::pin(
            self.redial
                .receive_loop(|g, _| Ok(vec![g]), |w| w.link.receive()),
        )
    }
    fn receive_raw(&self) -> Option<HostFuture<'_, Result<Vec<String>, CodeModeHostError>>> {
        Some(Box::pin(self.redial.receive_loop(
            |g, w| {
                Ok(vec![
                    g.encode(w.link.max_frame_bytes().unwrap_or(usize::MAX))?,
                ])
            },
            |w| match w.link.receive_raw() {
                Some(raw) => raw,
                None => Box::pin(async move {
                    let limit = w.link.max_frame_bytes().unwrap_or(usize::MAX);
                    w.link
                        .receive()
                        .await?
                        .into_iter()
                        .map(|f| f.encode(limit))
                        .collect()
                }),
            },
        )))
    }
    fn close<'a>(&'a self, _: &'a str) -> HostFuture<'a, ()> {
        Box::pin(async {})
    }
    fn max_frame_bytes(&self) -> Option<usize> {
        self.redial.current().and_then(|w| w.link.max_frame_bytes())
    }
    fn resumes(&self) -> Option<String> {
        self.redial.current().and_then(|w| w.link.resumes())
    }
    fn caches_local_tools(&self) -> bool {
        self.caches_local_tools
    }
    fn supports_tool_selection(&self) -> bool {
        self.tool_selection
            && !nanocode_tool_host::sim::mutated(
                nanocode_tool_host::sim::Mutation::AcceptorDropsSelection,
            )
    }
}

struct Ledger {
    requests: Arc<dyn HandRequests>,
    key: String,
    runtime: String,
    changes: Arc<Changes>,
}
impl Ledger {
    fn record(&self, req: RemoteRequest) -> PendingRequest {
        PendingRequest {
            id: req.id,
            key: self.key.clone(),
            runtime: self.runtime.clone(),
            session_id: req.session_id,
            call_id: req.call_id,
            turn_id: req.turn_id,
            reply: None,
        }
    }
}
impl RemoteLedger for Ledger {
    fn sent(&self, req: RemoteRequest) -> HostFuture<'_, Result<(), String>> {
        Box::pin(async move { self.requests.sent(&self.record(req)).await })
    }
    fn sent_after<'a>(
        &'a self,
        req: RemoteRequest,
        barrier: &'a dyn RemoteBarrier,
    ) -> HostFuture<'a, Result<(), String>> {
        Box::pin(async move { self.requests.sent_after(&self.record(req), barrier).await })
    }
    fn replied<'a>(
        &'a self,
        id: u64,
        reply: &'a RemoteReply,
    ) -> HostFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.requests
                .replied(&self.key, &self.runtime, id, reply)
                .await?;
            self.changes.bump();
            Ok(())
        })
    }
    fn rider(&self, id: u64, reply: &RemoteReply) -> Option<Carried> {
        self.requests.rider(&self.key, &self.runtime, id, reply)
    }
    fn rode(&self) {
        self.changes.bump();
    }
}

#[derive(Clone)]
struct Runtime {
    generation: u64,
    client: RemoteClient,
    catalog: Arc<RemoteCatalog>,
    resumes: Option<String>,
    recorded: Arc<str>,
    redial: Arc<Redial>,
    socket: Option<u64>,
}

#[derive(Clone, Default)]
struct Bound {
    hands: Option<Arc<dyn HandCalls>>,
    adopted: HashMap<String, (RemoteContext, Vec<Arc<dyn Tool>>)>,
}

type EncodedCatalog = (Arc<RemoteCatalog>, Arc<str>);

pub struct Acceptor {
    options: AcceptorOptions,
    authorize: Authorize,
    admit: Admit,
    requests: Arc<dyn HandRequests>,
    runtimes: Atom<nanocode_sync::Map<String, Runtime>>,
    encoded: Atom<nanocode_sync::Map<String, EncodedCatalog>>,
    catalogs: RemoteCatalogs,
    sockets: AtomicU64,
    changes: Arc<Changes>,
    attached: mpsc::Sender<String>,
    bindings: Atom<nanocode_sync::Map<String, Bound>>,
    stops: Atom<nanocode_sync::Map<String, Stops>>,
}

#[derive(Clone, Copy, Default)]
struct Stops {
    waiting: usize,
    count: u64,
}

struct Waiting<'a> {
    stops: &'a Atom<nanocode_sync::Map<String, Stops>>,
    session: String,
    count: u64,
}
impl Waiting<'_> {
    fn stopped(&self) -> bool {
        self.stops
            .read(|s| s.get(&self.session).is_some_and(|e| e.count != self.count))
    }
}
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.stops.update(|s| {
            if let Some(e) = s.get_mut(&self.session) {
                e.waiting -= 1;
                if e.waiting == 0 {
                    s.remove(&self.session);
                }
            }
        });
    }
}

pub struct Attached {
    acceptor: Arc<Acceptor>,
    key: String,
    socket: u64,
    wire: Arc<Wire>,
}
impl Attached {
    pub async fn ended(&self) {
        let mut ended = self.wire.ended.subscribe();
        drop(ended.wait_for(|e| *e).await);
    }
}
impl Drop for Attached {
    fn drop(&mut self) {
        self.wire.end();
        self.acceptor.dropped(&self.key, self.socket);
    }
}

fn greeting(c: &RemoteCatalog) -> RemoteFrame {
    RemoteFrame::Catalog {
        definitions: c.definitions.clone(),
        name: c.name.clone(),
        workspace: c.workspace.clone(),
        runtime_id: c.runtime_id.clone(),
        max_frame_bytes: c.max_frame_bytes,
        resumable: c.resumable,
        tool_selection: c.tool_selection,
        cancels_calls: c.cancels_calls,
        caches_local_tools: c.caches_local_tools,
        job_notices: c.job_notices,
        environment: c.environment.clone(),
        capabilities: c.capabilities.clone(),
        tools_only: c.tools_only,
        version: c.version.clone(),
        host: c.host.clone(),
    }
}

fn runtime_scope(recorded: &str) -> nanocode_digest::Hex {
    nanocode_digest::blake3(recorded.as_bytes()).to_hex()
}

fn from_hand(msg: String) -> CodeModeHostError {
    if msg == NOT_RECEIVED || msg == REQUEST_IN_USE {
        CodeModeHostError::unsent(msg)
    } else {
        CodeModeHostError::new(msg)
    }
}

impl Acceptor {
    pub fn new(
        options: AcceptorOptions,
        requests: Arc<dyn HandRequests>,
        authorize: impl Fn(&str, &HeaderMap) -> Result<Binding, Refusal> + Send + Sync + 'static,
    ) -> (Arc<Self>, mpsc::Receiver<String>) {
        Self::admitting(options, requests, authorize, |_, _| Ok(()))
    }

    pub fn admitting(
        options: AcceptorOptions,
        requests: Arc<dyn HandRequests>,
        authorize: impl Fn(&str, &HeaderMap) -> Result<Binding, Refusal> + Send + Sync + 'static,
        admit: impl Fn(&str, &RemoteCatalog) -> Result<(), String> + Send + Sync + 'static,
    ) -> (Arc<Self>, mpsc::Receiver<String>) {
        let (attached, attaches) = mpsc::channel(options.attaches_queued_max);
        let changes = Arc::new(Changes {
            count: AtomicU64::new(0),
            sender: watch::channel(0).0,
        });
        (
            Arc::new(Self {
                options,
                authorize: Box::new(authorize),
                admit: Box::new(admit),
                requests,
                runtimes: Atom::default(),
                encoded: Atom::default(),
                catalogs: RemoteCatalogs::default(),
                sockets: AtomicU64::new(0),
                changes,
                attached,
                bindings: Atom::default(),
                stops: Atom::default(),
            }),
            attaches,
        )
    }

    fn live(&self, key: &str) -> Option<(RemoteClient, Arc<RemoteCatalog>)> {
        self.runtimes.read(|r| {
            let rt = r.get(key).filter(|rt| rt.socket.is_some())?;
            Some((rt.client.clone(), Arc::clone(&rt.catalog)))
        })
    }

    pub async fn copy_between(
        &self,
        from_key: &str,
        from_path: &str,
        to_key: &str,
        to_path: &str,
    ) -> Result<crate::remote::PeerCopyResult, CodeModeHostError> {
        let (fc, _) = self
            .live(from_key)
            .ok_or_else(|| CodeModeHostError::new(format!("hand `{from_key}` is not connected")))?;
        let (tc, _) = self
            .live(to_key)
            .ok_or_else(|| CodeModeHostError::new(format!("hand `{to_key}` is not connected")))?;
        let fh = crate::remote::RemoteCodeModeHost::new(fc, Vec::new());
        let th = crate::remote::RemoteCodeModeHost::new(tc, Vec::new());
        crate::remote::copy_between(&fh, from_path, &th, to_path, from_key == to_key).await
    }

    #[must_use]
    pub fn connected(&self, key: &str) -> bool {
        self.live(key).is_some()
    }
    #[must_use]
    pub fn catalog(&self, key: &str) -> Option<Arc<RemoteCatalog>> {
        self.live(key).map(|(_, c)| c)
    }

    pub fn encoded_catalog(
        &self,
        key: &str,
        max_frame_bytes: usize,
    ) -> Option<Result<Arc<str>, CodeModeHostError>> {
        let catalog = self.catalog(key)?;
        if let Some(text) = self.encoded.read(|enc| {
            enc.get(key)
                .filter(|(kept, t)| {
                    t.len() <= max_frame_bytes
                        && (Arc::ptr_eq(kept, &catalog) || **kept == *catalog)
                })
                .map(|(_, t)| Arc::clone(t))
        }) {
            return Some(Ok(text));
        }
        let text: Arc<str> = match greeting(&catalog).encode(max_frame_bytes) {
            Ok(t) => t.into(),
            Err(e) => return Some(Err(e)),
        };
        self.encoded.update(|enc| {
            self.runtimes.read(|r| enc.retain(|k, _| r.contains_key(k)));
            enc.insert(key.to_owned(), (Arc::clone(&catalog), Arc::clone(&text)));
        });
        Some(Ok(text))
    }

    #[must_use]
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changes.sender.subscribe()
    }
    pub async fn settle(&self, session_id: &str) -> Result<(), String> {
        self.requests.settle(session_id).await
    }

    #[must_use]
    pub fn route(self: &Arc<Self>, resolve: ResolveKey) -> AcceptorRoute {
        AcceptorRoute {
            acceptor: Arc::clone(self),
            resolve,
            last: Atom::default(),
            routed: Atom::default(),
        }
    }

    fn bind(&self, key: &str, client: &RemoteClient) {
        let (hands, adopted) = self.bindings.read(|b| {
            b.get(key).map_or((None, Vec::new()), |b| {
                (b.hands.clone(), b.adopted.values().cloned().collect())
            })
        });
        if let Some(h) = hands {
            client.route_hands(h);
        }
        for (ctx, tools) in adopted {
            client.adopt(&ctx, tools);
        }
    }

    fn announce(&self, key: &str) {
        self.changes.bump();
        if self.attached.try_send(key.to_owned()).is_err() {
            nanocode_trace::warn!(key, "hand attach not queued: attaches_queued_max");
        }
    }

    fn resume(
        &self,
        key: &str,
        wire: &Arc<Wire>,
        catalog: &Arc<RemoteCatalog>,
        socket: u64,
    ) -> bool {
        let Some(resumes) = catalog.resumes() else {
            return false;
        };
        let Some(redial) = self.runtimes.read(|r| {
            let rt = r.get(key)?;
            (rt.resumes.as_deref() == Some(resumes)).then(|| Arc::clone(&rt.redial))
        }) else {
            return false;
        };
        if !redial.swap(Arc::clone(wire)) {
            return false;
        }
        if self.runtimes.update(|r| {
            if let Some(rt) = r.get_mut(key)
                && Arc::ptr_eq(&rt.redial, &redial)
            {
                rt.socket = Some(socket);
                rt.catalog = Arc::clone(catalog);
                true
            } else {
                false
            }
        }) {
            nanocode_trace::info!(stage = "hand.runtime.resumed", hand = key, runtime_scope = %runtime_scope(resumes), socket_id = socket, "hand resumed on a new socket");
        }
        self.announce(key);
        true
    }

    pub async fn attach(
        self: &Arc<Self>,
        key: String,
        catalog: RemoteCatalog,
        socket: impl RemoteLink,
    ) -> Result<Attached, String> {
        let catalog = Arc::new(catalog);
        let socket_id = self.sockets.fetch_add(1, Ordering::Relaxed) + 1;
        let wire = Arc::new(Wire {
            link: Box::new(socket),
            greeting: Slot::new(Some(greeting(&catalog))),
            ended: watch::channel(false).0,
        });
        let mk = |w, k| Attached {
            acceptor: Arc::clone(self),
            key: k,
            socket: socket_id,
            wire: w,
        };
        if self.resume(&key, &wire, &catalog, socket_id) {
            return Ok(mk(wire, key));
        }
        let resumes = catalog.resumes().map(str::to_owned);
        let recorded = resumes
            .clone()
            .unwrap_or_else(|| nanocode_platform::uuid_v4().to_string());
        let pending = self.requests.pending(&key, &recorded).await?;
        if self.resume(&key, &wire, &catalog, socket_id) {
            return Ok(mk(wire, key));
        }
        drop(wire.greeting.take());
        let redial = Arc::new(Redial {
            wire: watch::channel(Some(Arc::clone(&wire))).0,
            grace: self.options.reconnect_grace,
        });
        let ledger = Ledger {
            requests: Arc::clone(&self.requests),
            key: key.clone(),
            runtime: recorded.clone(),
            changes: Arc::clone(&self.changes),
        };
        let (client, driver, resumed) = RemoteClient::durable(
            Shared {
                redial: Arc::clone(&redial),
                caches_local_tools: catalog.caches_local_tools,
                tool_selection: catalog.tool_selection,
            },
            self.options.operation_timeout,
            pending,
            Arc::new(ledger),
        );
        let entry = Runtime {
            generation: socket_id,
            client,
            catalog,
            resumes,
            recorded: recorded.into(),
            redial: Arc::clone(&redial),
            socket: Some(socket_id),
        };
        let max = self.options.runtimes_max;
        let Ok(replaced) = self.runtimes.update(|r| {
            if !r.contains_key(&key) && r.len() >= max {
                return Err(());
            }
            Ok(r.insert(key.clone(), entry.clone()))
        }) else {
            redial.close();
            return Err(format!("hand {key} refused: runtimes_max ({max})"));
        };
        if let Some(old) = replaced {
            old.redial.close();
            nanocode_trace::info!(
                stage = "hand.runtime.replaced", hand = key.as_str(),
                runtime_scope = %runtime_scope(&entry.recorded),
                previous_runtime_scope = %runtime_scope(&old.recorded),
                socket_id, "hand installed a replacement runtime"
            );
        }
        self.bind(&key, &entry.client);
        for (_, reply) in resumed {
            nanocode_platform::spawn(async move {
                drop(reply.await);
            });
        }
        let (acceptor, ended) = (Arc::clone(self), key.clone());
        nanocode_platform::spawn(async move {
            let why = driver.await;
            acceptor.detach(&ended, socket_id);
            nanocode_trace::info!(key = %ended, %why, "hand runtime ended");
        });
        self.announce(&key);
        Ok(mk(wire, key))
    }

    fn dropped(&self, key: &str, socket: u64) {
        if let Some(recorded) = self.runtimes.update(|r| {
            let rt = r.get_mut(key)?;
            if rt.socket != Some(socket) {
                return None;
            }
            rt.socket = None;
            Some(Arc::clone(&rt.recorded))
        }) {
            nanocode_trace::info!(stage = "hand.socket.dropped", hand = key, runtime_scope = %runtime_scope(&recorded), socket_id = socket, "hand socket dropped");
        }
        self.changes.bump();
    }

    fn detach(&self, key: &str, generation: u64) {
        if let Some(rt) = self.runtimes.update(|r| {
            r.get(key)
                .is_some_and(|rt| rt.generation == generation)
                .then(|| r.remove(key))
                .flatten()
        }) {
            rt.redial.close();
        }
        self.changes.bump();
    }

    fn probe(&self, record: &PendingRequest) -> Option<u64> {
        let (client, socket) = self.runtimes.read(|r| {
            let rt = r
                .get(&record.key)
                .filter(|rt| rt.recorded.as_ref() == record.runtime)?;
            Some((rt.client.clone(), rt.socket?))
        })?;
        client.probe(record.id).ok()?;
        Some(socket)
    }

    async fn recover(
        &self,
        session_id: &str,
        call_id: &str,
    ) -> Result<Option<Value>, CodeModeHostError> {
        let started = nanocode_platform::now();
        let (mut changes, mut away, mut probed, mut request) = (self.changes(), None, None, None);
        let (outcome, result) = loop {
            let record = match self.requests.find(session_id, call_id).await {
                Ok(Some(rec)) => request.insert(rec),
                Ok(None) => {
                    break (
                        "not_recorded",
                        Err(CodeModeHostError::unrecorded(NOT_RECORDED)),
                    );
                }
                Err(e) => break ("ledger_error", Err(CodeModeHostError::new(e))),
            };
            if let Some(reply) = record.reply.take() {
                break match reply.map_err(from_hand) {
                    Ok(v) => ("reply_recovered", Ok(v)),
                    Err(e) if e.is_unsent() => ("not_dispatched", Err(e)),
                    Err(e) => ("hand_error", Err(e)),
                };
            }
            let rt_info = self.runtimes.read(|r| {
                r.get(&record.key)
                    .map(|rt| (Arc::clone(&rt.recorded), rt.socket))
            });
            let (deadline, expiry) = match rt_info {
                Some((rt, socket)) if rt.as_ref() == record.runtime => {
                    away = None;
                    if socket.is_some() && socket != probed {
                        probed = self.probe(record).or(probed);
                    }
                    (
                        self.options.operation_timeout.map(|t| started + t),
                        "operation_timeout",
                    )
                }
                Some(_) => {
                    break (
                        "runtime_replaced",
                        Err(CodeModeHostError::new(HAND_RESTARTED)),
                    );
                }
                None => (
                    Some(
                        *away.get_or_insert_with(nanocode_platform::now)
                            + self.options.reconnect_grace,
                    ),
                    "reconnect_grace_elapsed",
                ),
            };
            let Some(deadline) = deadline else {
                drop(changes.changed().await);
                continue;
            };
            let left = deadline.saturating_duration_since(nanocode_platform::now());
            if left.is_zero() {
                break (expiry, Err(CodeModeHostError::new(NOT_ANSWERED)));
            }
            drop(nanocode_platform::timeout(left, changes.changed()).await);
        };
        nanocode_trace::info!(
            stage = "hand.request.recovery",
            hand = request.as_ref().map(|r| r.key.as_str()),
            runtime_scope = request
                .as_ref()
                .map(|r| nanocode_trace::field::display(runtime_scope(&r.runtime))),
            request_id = request.as_ref().map(|r| r.id),
            outcome,
            "hand request recovery completed"
        );
        result
    }

    pub async fn serve<H: FnMut(Request) -> F, F: Future<Output = Reply>>(
        self: &Arc<Self>,
        io: Box<dyn Duplex>,
        other: H,
    ) {
        let mut conn = wire::Connection::new(io);
        let deadline = self.options.head_timeout;
        let Ok(Ok(head)) = nanocode_platform::timeout(deadline, conn.request_head()).await else {
            return;
        };
        let (io, unread) = conn.into_parts();
        let mut replay = wire::request_head(&head.method, &head.target, &head.headers);
        replay.extend_from_slice(&unread);
        let io = Replayed { io, unread: replay };
        let upgrade = head
            .headers
            .get(header::UPGRADE)
            .and_then(|v| v.to_str().ok());
        if head.target == self.options.path
            && upgrade.is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
        {
            if let Err(error) = self.upgrade(io).await {
                nanocode_trace::warn!(%error, "hand socket ended");
            }
            return;
        }
        drop(
            serve(
                Box::new(io),
                Options {
                    header_read_timeout: Some(deadline),
                },
                other,
            )
            .await,
        );
    }

    async fn upgrade(self: &Arc<Self>, io: Replayed) -> Result<(), String> {
        let (mut bound, mut offered, mut zstd) = (None, None, false);
        let callback = |req: &server::Request, mut res: server::Response| match (self.authorize)(
            req.uri().path(),
            req.headers(),
        ) {
            Ok(binding) => {
                bound = Some(binding);
                if let Some(d) = req.headers().get(CATALOG_HEADER)
                    && let Some(lease) = d.to_str().ok().and_then(|d| self.catalogs.lease(d))
                {
                    res.headers_mut().insert(CATALOG_HEADER, d.clone());
                    offered = Some(lease);
                }
                if negotiate_wire(req.headers().get(WIRE_HEADER).and_then(|v| v.to_str().ok()))
                    == Some(WIRE_ZSTD_STREAM)
                {
                    res.headers_mut()
                        .insert(WIRE_HEADER, HeaderValue::from_static(WIRE_ZSTD_STREAM));
                    zstd = true;
                }
                Ok(res)
            }
            Err(refusal) => {
                let mut rej = server::ErrorResponse::new(Some(refusal.body));
                *rej.status_mut() = refusal.status;
                Err(rej)
            }
        };
        let limit = self.options.frame_bytes_max;
        let config = WebSocketConfig {
            message_bytes_max: limit,
            frame_bytes_max: limit,
            ..WebSocketConfig::default()
        };
        let socket = accept_hdr_async_with_config(io, callback, Some(config))
            .await
            .map_err(|e| e.to_string())?;
        let key = bound
            .ok_or("a handshake that passed names its binding")?
            .key;
        let (mut sink, stream) = socket.split();
        let mut stream = stream.map(|m| m.map(WsFrame));
        let mut decoder = zstd.then(|| WireDecoder::new(limit));
        let first = async {
            loop {
                match (decoder.as_mut(), stream.next().await) {
                    (Some(dec), Some(Ok(WsFrame(Message::Binary(b))))) => match dec.decode(&b) {
                        Ok(mut frames) if !frames.is_empty() => {
                            return Some(Some(frames.remove(0)));
                        }
                        Ok(_) => {}
                        Err(_) => return Some(None),
                    },
                    (None, Some(Ok(WsFrame(Message::Text(t))))) => return Some(Some(t.into())),
                    (_, Some(Ok(_))) => return Some(None),
                    (_, Some(Err(_)) | None) => return None,
                }
            }
        };
        let (catalog, _lease) = read_held_catalog(
            first,
            self.options.catalog_timeout,
            limit,
            &self.catalogs,
            offered,
        )
        .await
        .map_err(|e| format!("hand {key}: {e}"))?;
        if let Err(reason) = (self.admit)(&key, &catalog) {
            let close = CloseFrame {
                code: CloseCode::Policy,
                reason: reason.as_str().into(),
            };
            drop(sink.send(Message::Close(Some(close))).await);
            return Err(format!("hand {key} refused: {reason}"));
        }
        let sink =
            sink.with(|f: WsFrame| std::future::ready(Ok::<_, nanocode_websocket::Error>(f.0)));
        let (writer, writing): (
            MessageWriter<WsFrame>,
            Pin<Box<dyn Future<Output = ()> + Send>>,
        ) = if zstd {
            let (w, f) = MessageWriter::new_bounded(
                sink,
                |b| WsFrame(Message::Binary(b)),
                limit.min(WIRE_CHUNK_BYTES_MAX),
            );
            (w, Box::pin(f))
        } else {
            let (w, f) = MessageWriter::new_text(sink);
            (w, Box::pin(f))
        };
        let (link, heartbeat) = websocket(
            stream,
            writer,
            Some(catalog.frame_limit(limit)),
            catalog.resumes().map(str::to_owned),
            decoder,
            classify_ws,
            || WsFrame(Message::Ping(Vec::new())),
            (self.options.ping, self.options.heartbeat_timeout),
        );
        let attached = self.attach(key, catalog, link).await?;
        let why = nanocode_sync::select! {
            why = heartbeat => why,
            () = writing => "socket write failed",
            () = attached.ended() => "socket closed",
        };
        drop(attached);
        Err(why.to_owned())
    }
}

struct Replayed {
    io: Box<dyn Duplex>,
    unread: Vec<u8>,
}
impl AsyncRead for Replayed {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.unread.is_empty() {
            return Pin::new(&mut self.io).poll_read(cx, buf);
        }
        let n = self.unread.len().min(buf.remaining());
        buf.put_slice(&self.unread[..n]);
        self.unread.drain(..n);
        Poll::Ready(Ok(()))
    }
}
impl AsyncWrite for Replayed {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        b: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, b)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

struct WsFrame(Message);
impl From<String> for WsFrame {
    fn from(text: String) -> Self {
        Self(Message::text(text))
    }
}
fn classify_ws(frame: WsFrame) -> SocketMessage<WsFrame> {
    match frame.0 {
        Message::Text(t) => SocketMessage::Text(t.into()),
        Message::Binary(b) => SocketMessage::Binary(b),
        Message::Ping(b) => SocketMessage::Ping(WsFrame(Message::Pong(b))),
        Message::Pong(_) => SocketMessage::Pong,
        Message::Close(_) => SocketMessage::Close,
        Message::Frame(_) => SocketMessage::Invalid("unexpected raw frame"),
    }
}

pub struct AcceptorRoute {
    acceptor: Arc<Acceptor>,
    resolve: ResolveKey,
    last: Atom<Option<String>>,
    routed: Atom<Option<Arc<dyn HandCalls>>>,
}

impl AcceptorRoute {
    fn key(&self) -> Option<String> {
        if let Some(k) = Option::clone(&self.last.get()) {
            return Some(k);
        }
        let k = (self.resolve)().now_or_never().flatten()?;
        self.last.set(Some(k.clone()));
        Some(k)
    }
    fn bound(&self, key: &str, change: impl Fn(&mut Bound)) {
        self.acceptor
            .bindings
            .update(|b| change(b.entry(key.to_owned()).or_default()));
    }
    fn unadopt(&self, op: &RemoteOperation) {
        if let RemoteOperation::Cancel { session_id } = op
            && let Some(key) = Option::clone(&self.last.get())
        {
            self.acceptor.bindings.update(|b| {
                if let Some(e) = b.get_mut(&key) {
                    e.adopted.remove(session_id);
                }
            });
        }
    }
    fn current(&self) -> Result<RemoteClient, CodeModeHostError> {
        Option::clone(&self.last.get())
            .and_then(|k| self.acceptor.live(&k))
            .map(|(c, _)| c)
            .ok_or_else(|| CodeModeHostError::unsent(NOT_CONNECTED))
    }

    async fn attached(&self, op: &RemoteOperation) -> Result<RemoteClient, CodeModeHostError> {
        if let RemoteOperation::Cancel { session_id }
        | RemoteOperation::CancelTurn {
            session_id,
            turn_id: None,
        } = op
        {
            self.acceptor.stops.update(|s| {
                if let Some(e) = s.get_mut(session_id) {
                    e.count += 1;
                }
            });
            return self.client().await;
        }
        let session = match op {
            RemoteOperation::Execute { context, .. }
            | RemoteOperation::Wait { context, .. }
            | RemoteOperation::Call { context, .. } => &context.session_id,
            _ => return self.client().await,
        };
        let count = self.acceptor.stops.update(|s| {
            let e = s.entry(session.clone()).or_default();
            e.waiting += 1;
            e.count
        });
        let waiting = Waiting {
            stops: &self.acceptor.stops,
            session: session.clone(),
            count,
        };
        let client = self.client().await?;
        if waiting.stopped() {
            return Err(CodeModeHostError::unsent(STOPPED_UNATTACHED));
        }
        Ok(client)
    }

    async fn client(&self) -> Result<RemoteClient, CodeModeHostError> {
        let deadline = nanocode_platform::now() + self.acceptor.options.reconnect_grace;
        let mut changes = self.acceptor.changes();
        loop {
            if let Some(key) = (self.resolve)().await {
                let live = self.acceptor.live(&key);
                self.last.set(Some(key.clone()));
                if let Some(hands) = Option::clone(&self.routed.get()) {
                    let bound = self.acceptor.bindings.read(|b| {
                        b.get(&key)
                            .and_then(|e| e.hands.as_ref())
                            .is_some_and(|h| Arc::ptr_eq(h, &hands))
                    });
                    if !bound {
                        self.bound(&key, |e| e.hands = Some(Arc::clone(&hands)));
                    }
                    if let Some((client, _)) = &live {
                        client.route_hands(hands);
                    }
                }
                if let Some((client, _)) = live {
                    return Ok(client);
                }
            }
            let left = deadline.saturating_duration_since(nanocode_platform::now());
            if left.is_zero() {
                return Err(CodeModeHostError::unsent(NOT_CONNECTED));
            }
            drop(nanocode_platform::timeout(left, changes.changed()).await);
        }
    }
}

impl RemoteTransport for AcceptorRoute {
    fn supports_tool_selection(&self) -> bool {
        self.current().is_ok_and(|c| c.supports_tool_selection())
    }
    fn request<'a>(
        &'a self,
        op: RemoteOperation,
        tools: Vec<Arc<dyn Tool>>,
        obs: Option<&'a mut dyn CodeModeObserver>,
    ) -> HostFuture<'a, Result<Option<CodeModeExecution>, CodeModeHostError>> {
        Box::pin(async move {
            let c = self.attached(&op).await?;
            self.unadopt(&op);
            c.request(op, tools, obs.map(|o| o as &mut dyn CodeModeObserver))
                .await
        })
    }
    fn request_after<'a>(
        &'a self,
        op: RemoteOperation,
        tools: Vec<Arc<dyn Tool>>,
        obs: Option<&'a mut dyn CodeModeObserver>,
        barrier: Arc<dyn RemoteBarrier>,
    ) -> HostFuture<'a, Result<Option<CodeModeExecution>, CodeModeHostError>> {
        Box::pin(async move {
            self.attached(&op)
                .await?
                .request_after(
                    op,
                    tools,
                    obs.map(|o| o as &mut dyn CodeModeObserver),
                    barrier,
                )
                .await
        })
    }
    fn call(&self, op: RemoteOperation) -> HostFuture<'_, Result<Value, CodeModeHostError>> {
        Box::pin(async move { self.attached(&op).await?.call(op).await })
    }
    fn call_after(
        &self,
        op: RemoteOperation,
        barrier: Arc<dyn RemoteBarrier>,
    ) -> HostFuture<'_, Result<Value, CodeModeHostError>> {
        Box::pin(async move { self.attached(&op).await?.call_after(op, barrier).await })
    }
    fn call_output(
        &self,
        op: RemoteOperation,
        barrier: Option<Arc<dyn RemoteBarrier>>,
    ) -> HostFuture<'_, Result<crate::ToolOutput, CodeModeHostError>> {
        Box::pin(async move { self.attached(&op).await?.call_output(op, barrier).await })
    }
    fn recover<'a>(
        &'a self,
        ctx: &'a RemoteContext,
    ) -> Option<HostFuture<'a, Result<Option<Value>, CodeModeHostError>>> {
        Some(Box::pin(
            self.acceptor.recover(&ctx.session_id, &ctx.call_id),
        ))
    }
    fn adopt(&self, ctx: &RemoteContext, tools: Vec<Arc<dyn Tool>>) {
        let Some(key) = self.key() else { return };
        let kept = RemoteContext {
            history: Arc::default(),
            ..ctx.clone()
        };
        self.bound(&key, |b| {
            b.adopted
                .insert(ctx.session_id.clone(), (kept.clone(), tools.clone()));
        });
        if let Ok(c) = self.current() {
            c.adopt(ctx, tools);
        }
    }
    fn delivered(&self, ctx: &RemoteContext, exec: &CodeModeExecution) {
        if let Ok(c) = self.current() {
            c.delivered(ctx, exec);
        }
    }
    fn route_hands(&self, hands: Arc<dyn HandCalls>) {
        self.routed.set(Some(Arc::clone(&hands)));
        if let Some(k) = self.key() {
            self.bound(&k, |b| b.hands = Some(Arc::clone(&hands)));
        }
        if let Ok(c) = self.current() {
            c.route_hands(hands);
        }
    }
    fn notify(&self, op: RemoteOperation) -> Result<(), CodeModeHostError> {
        self.unadopt(&op);
        self.current()?.notify(op)
    }
    fn detach_turn(
        &self,
        session_id: &str,
        obs: &mut (dyn FnMut(&str) -> Box<dyn CodeModeObserver> + Send),
    ) -> Result<(), CodeModeHostError> {
        self.current()?.detach_turn(session_id, obs)
    }
}
