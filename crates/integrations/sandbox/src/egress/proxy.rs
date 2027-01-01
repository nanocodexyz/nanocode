use crate::egress::{
    address::{
        Addresses, Cidr, Literal, TAILNET_SUFFIX, host_matches, is_public, literal, reachable,
    },
    redact::{self, Injecting},
    tls::Tls,
    wire::{Called, Calls, Credential, Grant, Report, Secret},
};
use nanocode_bytes::Bytes;
use nanocode_executor::{JoinHandle, TcpListener, TcpStream, UnixListener, lookup_host};
use nanocode_http::{
    server::{self, OnUpgrade, Outgoing, Reply, Upgraded},
    types::{
        Method, StatusCode, Uri,
        header::{self, HeaderMap, HeaderValue},
        uri::Authority as UriAuthority,
    },
    wire::WireError,
};
use nanocode_io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use nanocode_platform::{MissedTickBehavior, interval_at, sleep, spawn_task, timeout};
use nanocode_sync::{Atom, Duplex, Signal, mpsc, pipe};
use nanocode_sys::base64::STANDARD;
use nanocode_trace::{debug, error, info, warn};
use rustls::pki_types::ServerName;
use std::{
    any::Any,
    collections::{HashMap, VecDeque},
    error::Error,
    future::Future,
    io::{self, ErrorKind},
    mem,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const HOP: &str = "connection keep-alive proxy-authenticate proxy-authorization proxy-connection te trailer transfer-encoding";
const LOCAL: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

pub type Failure = Box<dyn Error + Send + Sync>;
pub type Slot = Arc<dyn Any + Send + Sync>;
pub type Upstream = Box<dyn Duplex>;
pub type Resolving = Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send>>;
pub type Dialing = Pin<Box<dyn Future<Output = io::Result<Upstream>> + Send>>;

pub trait Authority: Send + Sync + 'static {
    fn grant(
        &self,
        credential: &Credential,
    ) -> impl Future<Output = Result<Option<Grant>, Failure>> + Send;
    fn report(&self, report: &Report) -> impl Future<Output = Result<(), Failure>> + Send;
    fn cached(&self) -> bool {
        true
    }
}

pub struct Fixed(pub Grant);

impl Authority for Fixed {
    async fn grant(&self, _: &Credential) -> Result<Option<Grant>, Failure> {
        Ok(Some(self.0.clone()))
    }
    async fn report(&self, _: &Report) -> Result<(), Failure> {
        Ok(())
    }
    fn cached(&self) -> bool {
        false
    }
}

#[must_use]
pub fn chain(error: &(dyn Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(next) = cause {
        text.push_str(": ");
        text.push_str(&next.to_string());
        cause = next.source();
    }
    text
}

pub trait Dial: Send + Sync + 'static {
    fn resolve(&self, host: &str, port: u16) -> Resolving;
    fn connect(&self, address: SocketAddr) -> Dialing;
}

struct Network;

impl Dial for Network {
    fn resolve(&self, host: &str, port: u16) -> Resolving {
        let host = host.to_owned();
        Box::pin(async move { Ok(lookup_host((host.as_str(), port)).await?.collect()) })
    }

    fn connect(&self, address: SocketAddr) -> Dialing {
        Box::pin(async move {
            let stream = TcpStream::connect(address).await?;
            drop(stream.set_nodelay(true));
            Ok(Box::new(stream) as Upstream)
        })
    }
}

#[derive(Clone, Copy, Default)]
pub struct Caching {
    pub granted: Duration,
    pub refused: Duration,
    pub recheck: Duration,
    pub gather: Duration,
    pub most: usize,
    pub flight: Duration,
}

#[derive(Clone, Copy)]
pub struct Reporting {
    pub every: Duration,
    pub batch: usize,
    pub hosts: usize,
    pub refused_hosts: usize,
    pub other: &'static str,
    pub queue: usize,
    pub pending: usize,
    pub kept: Duration,
}

pub enum Identity {
    Fixed(Credential),
    Basic,
    Addresses(Arc<Addresses>),
}

pub enum Reach {
    Public {
        deny: Vec<Cidr>,
    },
    Listed {
        hosts: Vec<String>,
        private_hosts: Vec<String>,
        tailnet: Option<SocketAddr>,
    },
}

#[derive(Clone, Copy)]
pub struct Texts {
    pub client: &'static str,
    pub needs_credential: &'static str,
    pub realm: &'static str,
    pub unreachable: &'static str,
    pub stale: &'static str,
    pub private: fn(&str) -> String,
    pub refused: fn(&str) -> String,
    pub compressed: &'static str,
}

#[derive(Clone, Copy)]
pub struct Limits {
    pub connections: usize,
    pub per_source: usize,
    pub connect: Duration,
    pub idle_headers: Duration,
    pub idle_tunnel: Duration,
}

pub struct Rules {
    pub caching: Caching,
    pub reporting: Option<Reporting>,
    pub identity: Identity,
    pub reach: Reach,
    pub passthrough: Vec<String>,
    pub injecting: Injecting,
    pub intercept_port: Option<u16>,
    pub texts: Texts,
    pub limits: Limits,
}

type Key = Arc<Credential>;
type Refusal = Box<Reply>;

struct Client {
    credential: Key,
    grant: Grant,
}

impl Client {
    fn pattern(&self, host: &str) -> Option<String> {
        self.grant
            .secrets
            .iter()
            .find_map(|s| s.binds(host))
            .map(str::to_owned)
    }
}

#[derive(Clone)]
enum Verdict {
    Granted(Arc<Client>),
    Refused,
    Unreachable,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Route,
    Recheck,
    Inject,
}

#[derive(Clone)]
struct Answer {
    generation: u64,
    at: Instant,
    verdict: Verdict,
}

struct Flight {
    at: Instant,
    asking: AtomicBool,
    started: AtomicBool,
    answer: OnceLock<Answer>,
    answered: Signal,
}

struct Lookups<A> {
    authority: Arc<A>,
    client: &'static str,
    caching: Caching,
    generation: AtomicU64,
    known: Atom<nanocode_sync::Map<Key, Answer>>,
    flights: Atom<nanocode_sync::Map<Key, Arc<Flight>>>,
}

impl<A: Authority> Lookups<A> {
    async fn ask(&self, key: &Key) -> Answer {
        let (generation, at) = (
            self.generation.fetch_add(1, Ordering::Relaxed),
            Instant::now(),
        );
        let verdict = match self.authority.grant(key).await {
            Ok(Some(grant)) => match grant.invalid_path() {
                Some(path) => {
                    let (client, name) = (self.client, &key.name);
                    error!(%name, "{client} {name}'s grant scopes a secret to {path:?}, which is not a path");
                    Verdict::Unreachable
                }
                None => Verdict::Granted(Arc::new(Client {
                    credential: Arc::clone(key),
                    grant,
                })),
            },
            Ok(None) => Verdict::Refused,
            Err(error) => {
                let (client, name) = (self.client, &key.name);
                error!(%name, "resolving {client} {name} failed: {}", chain(&*error));
                Verdict::Unreachable
            }
        };
        Answer {
            generation,
            at,
            verdict,
        }
    }

    async fn resolve(self: &Arc<Self>, key: &Key, purpose: Purpose) -> Verdict {
        if !self.authority.cached() {
            return self.ask(key).await.verdict;
        }
        let keep = match purpose {
            Purpose::Inject => None,
            Purpose::Recheck => Some(self.caching.recheck),
            Purpose::Route => Some(self.caching.granted),
        };
        if let Some(keep) = keep
            && let Some(v) = self.known.read(|known| {
                let h = known.get(key)?;
                let k = if matches!(h.verdict, Verdict::Granted(_)) {
                    keep
                } else {
                    keep.min(self.caching.refused)
                };
                (h.at.elapsed() < k).then(|| h.verdict.clone())
            })
        {
            return v;
        }
        let answer = if purpose == Purpose::Inject {
            self.shared(key).await
        } else {
            self.ask(key).await
        };
        if !matches!(answer.verdict, Verdict::Unreachable) {
            self.known.update(|known| {
                if known.len() > self.caching.most {
                    known.retain(|_, h| h.at.elapsed() < self.caching.granted);
                }
                if known.len() > self.caching.most {
                    known.clear();
                }
                if known
                    .get(key)
                    .is_none_or(|h| h.generation < answer.generation)
                {
                    known.insert(Arc::clone(key), answer.clone());
                }
            });
        }
        answer.verdict
    }

    async fn shared(self: &Arc<Self>, key: &Key) -> Answer {
        let flight = self.flights.update(|flights| {
            if let Some(f) = flights
                .get(key)
                .filter(|f| !f.asking.load(Ordering::Acquire))
            {
                return Arc::clone(f);
            }
            flights.retain(|_, f| f.at.elapsed() < self.caching.flight);
            let f = Arc::new(Flight {
                at: Instant::now(),
                asking: AtomicBool::new(false),
                started: AtomicBool::new(false),
                answer: OnceLock::new(),
                answered: Signal::new(),
            });
            flights.insert(Arc::clone(key), Arc::clone(&f));
            f
        });
        if !flight.started.swap(true, Ordering::AcqRel) {
            let (this, state, asking) = (Arc::clone(self), Arc::clone(&flight), Arc::clone(key));
            spawn_task(async move {
                sleep(this.caching.gather).await;
                state.asking.store(true, Ordering::Release);
                drop(state.answer.set(this.ask(&asking).await));
                state.answered.fire();
                this.flights.update(|flights| {
                    if flights.get(&asking).is_some_and(|f| Arc::ptr_eq(f, &state)) {
                        flights.remove(&asking);
                    }
                });
            });
        }
        flight.answered.wait().await;
        flight.answer.get().cloned().unwrap_or(Answer {
            generation: 0,
            at: Instant::now(),
            verdict: Verdict::Unreachable,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    Intercepted,
    Tunneled,
    Refused,
}

type AuditEntry = (String, u16, Kind);
type AuditCount = (Key, AuditEntry, Option<String>);

struct Audit {
    counts: mpsc::Sender<AuditCount>,
    lost: Arc<AtomicU64>,
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |s| i64::try_from(s.as_secs()).unwrap_or(i64::MAX))
}

impl Audit {
    fn start<A: Authority>(authority: Arc<A>, reporting: Reporting) -> Self {
        let (counts, mut rx) = mpsc::channel::<AuditCount>(reporting.queue);
        let lost = Arc::new(AtomicU64::new(0));
        let lost_bg = Arc::clone(&lost);
        spawn_task(async move {
            let mut held: HashMap<Key, HashMap<AuditEntry, (i64, i64)>> = HashMap::new();
            let mut pending: VecDeque<(i64, Report)> = VecDeque::new();
            let mut tick = interval_at(nanocode_platform::now() + reporting.every, reporting.every);
            tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                nanocode_sync::select! {
                    _ = tick.tick() => {
                        let dropped = lost_bg.swap(0, Ordering::Relaxed);
                        if dropped > 0 {
                            error!("egress audit queue full: {dropped} counts lost since the last report");
                        }
                        flush_audit(&*authority, &reporting, &mut held, &mut pending).await;
                    }
                    count = rx.recv() => match count {
                        Some((cred, mut entry, pattern)) => {
                            let hand = held.entry(cred).or_default();
                            if !hand.contains_key(&entry) {
                                let cap = if entry.2 == Kind::Refused { reporting.refused_hosts } else { reporting.hosts };
                                let same = hand.keys().filter(|s| s.2 == entry.2 && s.0 != reporting.other && s.1 != 0).count();
                                if same >= cap {
                                    entry.0 = pattern.unwrap_or_else(|| reporting.other.into());
                                    entry.1 = 0;
                                }
                            }
                            let tally = hand.entry(entry).or_default();
                            tally.0 += 1;
                            tally.1 = now_secs();
                        }
                        None => return,
                    },
                }
            }
        });
        Self { counts, lost }
    }
}

async fn flush_audit<A: Authority>(
    authority: &A,
    reporting: &Reporting,
    held: &mut HashMap<Key, HashMap<AuditEntry, (i64, i64)>>,
    pending: &mut VecDeque<(i64, Report)>,
) {
    let now = now_secs();
    let entries: Vec<_> = mem::take(held)
        .into_iter()
        .flat_map(|(k, called)| called.into_iter().map(move |(e, t)| (Arc::clone(&k), e, t)))
        .collect();
    for batch in entries.chunks(reporting.batch) {
        let mut callers: Vec<Calls> = Vec::new();
        for (key, (host, port, kind), (requests, at)) in batch {
            let called = Called {
                host: host.clone(),
                intercepted: *kind == Kind::Intercepted,
                port: i32::from(*port),
                refused: *kind == Kind::Refused,
                requests: *requests,
                at: Some(*at),
            };
            match callers.iter_mut().find(|c| c.caller == **key) {
                Some(c) => c.called.push(called),
                None => callers.push(Calls {
                    called: vec![called],
                    caller: Credential::clone(key),
                }),
            }
        }
        let id = nanocode_platform::uuid_v4().simple().to_string();
        pending.push_back((now, Report { id, callers }));
    }
    let kept = i64::try_from(reporting.kept.as_secs()).unwrap_or(i64::MAX);
    let mut dropped = 0;
    while pending.front().is_some_and(|(made, _)| {
        pending.len() > reporting.pending || *made < now.saturating_sub(kept)
    }) {
        pending.pop_front();
        dropped += 1;
    }
    if dropped > 0 {
        error!("egress reports dropped unsent: {dropped}, the backend didn't take them in time");
    }
    while let Some((_, report)) = pending.front() {
        if let Err(error) = authority.report(report).await {
            warn!(
                "egress report not sent, kept for the next: {}",
                chain(&*error)
            );
            return;
        }
        pending.pop_front();
    }
}

#[derive(Default)]
struct Log {
    denied: Atom<Vec<String>>,
    unreachable: Atom<Vec<String>>,
}

pub struct Proxy<A: Authority> {
    lookups: Arc<Lookups<A>>,
    audit: Option<Audit>,
    log: Option<Arc<Log>>,
    tls: Arc<Tls>,
    rules: Rules,
    dial: Arc<dyn Dial>,
}

struct Admitted {
    source: IpAddr,
    ended: mpsc::UnboundedSender<IpAddr>,
}

impl Drop for Admitted {
    fn drop(&mut self) {
        self.ended.send(self.source).ok();
    }
}

impl<A: Authority> Proxy<A> {
    pub fn new(authority: Arc<A>, tls: Arc<Tls>, rules: Rules) -> Self {
        Self {
            lookups: Arc::new(Lookups {
                authority: Arc::clone(&authority),
                client: rules.texts.client,
                caching: rules.caching,
                generation: AtomicU64::new(1),
                known: Atom::default(),
                flights: Atom::default(),
            }),
            audit: rules.reporting.map(|r| Audit::start(authority, r)),
            log: None,
            tls,
            rules,
            dial: Arc::new(Network),
        }
    }

    #[must_use]
    pub fn dialing(mut self, dial: Arc<dyn Dial>) -> Self {
        self.dial = dial;
        self
    }

    pub async fn accept<T, F, Fut>(self: Arc<Self>, mut next: F)
    where
        T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
        F: FnMut() -> Fut,
        Fut: Future<Output = Option<(T, IpAddr)>>,
    {
        let (ended, mut endings) = mpsc::unbounded_channel();
        let (mut open, mut total) = (HashMap::<IpAddr, usize>::new(), 0usize);
        let limits = self.rules.limits;
        while let Some((stream, source)) = next().await {
            while let Ok(gone) = endings.try_recv() {
                total = total.saturating_sub(1);
                if let Some(count) = open.get_mut(&gone) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        open.remove(&gone);
                    }
                }
            }
            let count = open.entry(source).or_default();
            if total >= limits.connections || *count >= limits.per_source {
                if *count == 0 {
                    open.remove(&source);
                }
                continue;
            }
            *count += 1;
            total += 1;
            let slot: Slot = Arc::new(Admitted {
                source,
                ended: ended.clone(),
            });
            let proxy = Arc::clone(&self);
            nanocode_platform::spawn(async move { proxy.serve(stream, slot, source).await });
        }
    }

    pub async fn serve<T>(self: Arc<Self>, stream: T, slot: Slot, source: IpAddr)
    where
        T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let proxy = Arc::clone(&self);
        let opts = server::Options {
            header_read_timeout: Some(self.rules.limits.idle_headers),
        };
        let served = server::serve(Box::new(stream), opts, move |req| {
            Arc::clone(&proxy).handle(req, Arc::clone(&slot), source)
        })
        .await;
        if let Err(error) = served
            && !matches!(error, WireError::Closed { .. } | WireError::Truncated)
        {
            warn!("egress connection: {error}");
        }
    }

    async fn client(
        &self,
        headers: &HeaderMap,
        source: IpAddr,
        purpose: Purpose,
    ) -> Result<Arc<Client>, Refusal> {
        let cred = match &self.rules.identity {
            Identity::Fixed(c) => Some(c.clone()),
            Identity::Addresses(a) => a.name(source).map(|name| Credential {
                name,
                token: String::new(),
            }),
            Identity::Basic => credential(headers),
        };
        let cred = cred.ok_or_else(|| self.needs_credential())?;
        match self.lookups.resolve(&Arc::new(cred), purpose).await {
            Verdict::Granted(client) => Ok(client),
            Verdict::Refused => Err(self.needs_credential()),
            Verdict::Unreachable => Err(refuse(
                StatusCode::BAD_GATEWAY,
                self.rules.texts.unreachable,
            )),
        }
    }

    fn count(&self, client: &Client, host: &str, port: u16, kind: Kind) {
        if let Some(audit) = &self.audit {
            let pattern = (kind == Kind::Intercepted)
                .then(|| client.pattern(host))
                .flatten();
            let entry = (host.chars().take(253).collect(), port, kind);
            if audit
                .counts
                .try_send((Arc::clone(&client.credential), entry, pattern))
                .is_err()
            {
                audit.lost.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn noted(&self, host: &str, denied: bool) {
        if let Some(log) = &self.log {
            let list = if denied {
                &log.denied
            } else {
                &log.unreachable
            };
            list.update(|hosts| hosts.push(host.to_owned()));
        }
    }

    fn allowed(&self, host: &str) -> Result<(), Refusal> {
        let Reach::Listed { hosts, .. } = &self.rules.reach else {
            return Ok(());
        };
        if hosts.iter().any(|p| host_matches(p, host)) {
            return Ok(());
        }
        self.noted(host, true);
        Err(refuse(
            StatusCode::FORBIDDEN,
            &(self.rules.texts.refused)(host),
        ))
    }

    fn secrets<'a>(&self, client: &'a Client, host: &str, path: &str) -> Vec<&'a Secret> {
        match self.rules.injecting {
            Injecting::Swap { .. } => client.grant.bound(host, path),
            Injecting::Set => client.grant.set(host, path),
        }
    }

    fn intercepts(&self, client: &Client, host: &str, port: u16) -> bool {
        let bound = match self.rules.injecting {
            Injecting::Swap { .. } => client.pattern(host).is_some(),
            Injecting::Set => client.grant.secrets.iter().any(|s| s.sets(host)),
        };
        self.rules.intercept_port.is_none_or(|only| only == port)
            && bound
            && !self.rules.passthrough.iter().any(|p| host_matches(p, host))
    }

    async fn handle(
        self: Arc<Self>,
        request: server::Request,
        slot: Slot,
        source: IpAddr,
    ) -> Reply {
        let connect = request.method == Method::CONNECT;
        let mut client = self.client(&request.headers, source, Purpose::Route).await;
        if let Ok(known) = &client
            && connect
            && let Ok(authority) = request.target.parse::<UriAuthority>()
            && known
                .pattern(&authority.host().to_ascii_lowercase())
                .is_none()
        {
            client = self
                .client(&request.headers, source, Purpose::Recheck)
                .await;
        }
        match client {
            Err(r) => *r,
            Ok(c) if connect => self.connect(c, request, slot).await,
            Ok(c) => self.plain(&c, request, slot).await.unwrap_or_else(|r| *r),
        }
    }

    async fn dial(&self, host: &str, port: u16) -> Result<Upstream, Refusal> {
        let connect = self.rules.limits.connect;
        let failed = || {
            self.noted(host, false);
            refuse(
                StatusCode::BAD_GATEWAY,
                &format!("{host}:{port} can't be reached."),
            )
        };
        let (private_hosts, deny) = match &self.rules.reach {
            Reach::Public { deny } => (None, deny.as_slice()),
            Reach::Listed {
                private_hosts,
                tailnet,
                ..
            } => {
                let name = host.trim_end_matches('.').to_ascii_lowercase();
                if let Some(server) = tailnet
                    && name.ends_with(TAILNET_SUFFIX)
                {
                    return match timeout(connect, socks(*server, &name, port)).await {
                        Ok(Ok(stream)) => Ok(Box::new(stream)),
                        _ => Err(failed()),
                    };
                }
                (Some(private_hosts), &[][..])
            }
        };
        let unresolved = || {
            self.noted(host, false);
            refuse(
                StatusCode::BAD_GATEWAY,
                &format!("{host} does not resolve."),
            )
        };
        let addresses: Vec<SocketAddr> = match literal(host) {
            Literal::Address(ip) => vec![SocketAddr::new(ip, port)],
            Literal::Malformed => return Err(unresolved()),
            Literal::Name => {
                let name = host
                    .strip_prefix('[')
                    .and_then(|h| h.strip_suffix(']'))
                    .unwrap_or(host);
                timeout(connect, self.dial.resolve(name, port))
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .ok_or_else(unresolved)?
            }
        };
        let addresses: Vec<SocketAddr> = match private_hosts {
            None if addresses.is_empty() || !addresses.iter().all(|a| reachable(a.ip(), deny)) => {
                Vec::new()
            }
            None => addresses,
            Some(private) if private.iter().any(|p| host_matches(p, host)) => addresses,
            Some(_) => addresses
                .into_iter()
                .filter(|a| is_public(a.ip()))
                .collect(),
        };
        if addresses.is_empty() {
            self.noted(host, false);
            return Err(refuse(
                StatusCode::FORBIDDEN,
                &(self.rules.texts.private)(host),
            ));
        }
        for address in addresses {
            if let Ok(Ok(stream)) = timeout(connect, self.dial.connect(address)).await {
                return Ok(stream);
            }
        }
        Err(failed())
    }

    async fn connect(
        self: Arc<Self>,
        client: Arc<Client>,
        mut request: server::Request,
        slot: Slot,
    ) -> Reply {
        let (Ok(authority), Some(upgrade)) = (
            request.target.parse::<UriAuthority>(),
            request.upgrade.take(),
        ) else {
            return text(StatusCode::BAD_REQUEST, "CONNECT needs host:port.");
        };
        let (host, port) = (host_of(&authority), authority.port_u16().unwrap_or(443));
        if let Err(r) = self.allowed(&host) {
            return *r;
        }
        if self.intercepts(&client, &host, port) {
            self.count(&client, &host, port, Kind::Intercepted);
            nanocode_platform::spawn(async move {
                match upgrade.await {
                    Ok(upgraded) => self.intercept(client, host, port, upgraded, slot).await,
                    Err(error) => warn!("egress upgrade: {error}"),
                }
            });
            return Reply::empty();
        }
        let upstream = match self.dial(&host, port).await {
            Ok(upstream) => upstream,
            Err(r) => {
                self.count(&client, &host, port, Kind::Refused);
                return *r;
            }
        };
        self.count(&client, &host, port, Kind::Tunneled);
        let idle = self.rules.limits.idle_tunnel;
        nanocode_platform::spawn(async move {
            match upgrade.await {
                Ok(upgraded) => pipe(upgraded, upstream, idle).await,
                Err(error) => warn!("egress upgrade: {error}"),
            }
            drop(slot);
        });
        Reply::empty()
    }

    async fn intercept(
        self: Arc<Self>,
        client: Arc<Client>,
        host: String,
        port: u16,
        upgraded: Upgraded,
        slot: Slot,
    ) {
        let config = match self.tls.server(&host) {
            Ok(c) => c,
            Err(e) => return error!("egress certificate for {host} failed: {e:#}"),
        };
        let error = match timeout(
            self.rules.limits.connect,
            nanocode_tls::accept(config, upgraded),
        )
        .await
        {
            Ok(Ok(tls)) => {
                let proxy = Arc::clone(&self);
                let opts = server::Options {
                    header_read_timeout: Some(self.rules.limits.idle_headers),
                };
                let served = server::serve(Box::new(tls), opts, move |req| {
                    let (proxy, client, host, slot) = (
                        Arc::clone(&proxy),
                        Arc::clone(&client),
                        host.clone(),
                        Arc::clone(&slot),
                    );
                    async move {
                        proxy
                            .forward(&client, &host, port, req, slot)
                            .await
                            .unwrap_or_else(|r| *r)
                    }
                });
                return drop(served.await);
            }
            Ok(Err(e)) => e.to_string(),
            Err(_) => "no handshake in time".to_owned(),
        };
        let name = &client.credential.name;
        info!(%name, "egress TLS from {name} for {host}: {error}");
    }

    async fn forward(
        &self,
        client: &Client,
        host: &str,
        port: u16,
        request: server::Request,
        slot: Slot,
    ) -> Result<Reply, Refusal> {
        let client = match self
            .lookups
            .resolve(&client.credential, Purpose::Inject)
            .await
        {
            Verdict::Granted(c) => c,
            Verdict::Refused => {
                return Err(refuse(
                    StatusCode::PROXY_AUTHENTICATION_REQUIRED,
                    self.rules.texts.stale,
                ));
            }
            Verdict::Unreachable => {
                return Err(refuse(
                    StatusCode::BAD_GATEWAY,
                    self.rules.texts.unreachable,
                ));
            }
        };
        let (upgrade, mut req, length) = outgoing(request)?;
        req.headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity"),
        );
        let injecting = self.rules.injecting;
        let bound = self.secrets(&client, host, &req.target);
        let pairs = redact::substitute(&mut req.headers, &bound, injecting);
        if let Ok(value) = HeaderValue::try_from(host) {
            req.headers.insert(header::HOST, value);
        }
        let stream = self.dial(host, port).await?;
        let name = ServerName::try_from(host.to_owned())
            .map_err(|_| refuse(StatusCode::BAD_REQUEST, "Invalid host."))?;
        let tls = timeout(
            self.rules.limits.connect,
            nanocode_tls::connect(self.tls.upstream(), name, stream),
        )
        .await
        .unwrap_or_else(|_| Err(ErrorKind::TimedOut.into()))
        .map_err(|e| {
            self.noted(host, false);
            refuse(
                StatusCode::BAD_GATEWAY,
                &format!("TLS to {host} failed: {e}"),
            )
        })?;
        let sealed = injecting == Injecting::Set && !bound.is_empty();
        let response = self.send(tls, req, length).await?;
        Ok(self.relay(response, upgrade, Some(pairs), slot, sealed))
    }

    async fn plain(
        &self,
        client: &Client,
        request: server::Request,
        slot: Slot,
    ) -> Result<Reply, Refusal> {
        let uri = request
            .target
            .parse::<Uri>()
            .map_err(|_| refuse(StatusCode::BAD_REQUEST, "Invalid request target."))?;
        let (Some("http"), Some(authority)) = (uri.scheme_str(), uri.authority()) else {
            return Err(refuse(
                StatusCode::BAD_REQUEST,
                "Send HTTPS through CONNECT and plain HTTP as an absolute URL.",
            ));
        };
        let (host, port) = (host_of(authority), authority.port_u16().unwrap_or(80));
        self.allowed(&host)?;
        let dialed = self.dial(&host, port).await;
        self.count(
            client,
            &host,
            port,
            if dialed.is_ok() {
                Kind::Tunneled
            } else {
                Kind::Refused
            },
        );
        let stream = dialed?;
        let (upgrade, req, length) = outgoing(request)?;
        let response = self.send(stream, req, length).await?;
        Ok(self.relay(response, upgrade, None, slot, false))
    }

    fn needs_credential(&self) -> Refusal {
        let mut r = text(
            StatusCode::PROXY_AUTHENTICATION_REQUIRED,
            self.rules.texts.needs_credential,
        );
        if let Ok(realm) = HeaderValue::from_str(self.rules.texts.realm) {
            r.headers.insert(header::PROXY_AUTHENTICATE, realm);
        }
        Box::new(r)
    }

    async fn send<T: Duplex + 'static>(
        &self,
        io: T,
        req: server::Request,
        length: Option<u64>,
    ) -> Result<server::Exchanged, Refusal> {
        timeout(
            self.rules.limits.idle_tunnel,
            server::send(
                Box::new(io),
                &req.method,
                &req.target,
                req.headers,
                req.body,
                length,
            ),
        )
        .await
        .map_err(|_| {
            refuse(
                StatusCode::GATEWAY_TIMEOUT,
                "The host sent no answer in time.",
            )
        })?
        .map_err(|e| refuse(StatusCode::BAD_GATEWAY, &format!("upstream: {e}")))
    }

    fn relay(
        &self,
        server::Exchanged { head, body }: server::Exchanged,
        client: Option<OnUpgrade>,
        pairs: Option<redact::Redactions>,
        slot: Slot,
        sealed: bool,
    ) -> Reply {
        let (status, mut reason, mut headers) = (head.status, head.reason, head.headers);
        let pairs = pairs.filter(|p| !p.is_empty());
        let compressed = pairs.is_some()
            && headers
                .get(header::CONTENT_ENCODING)
                .is_some_and(|c| !c.as_bytes().eq_ignore_ascii_case(b"identity"));
        let upgraded = status == StatusCode::SWITCHING_PROTOCOLS;
        if compressed || (sealed && upgraded) {
            return text(StatusCode::BAD_GATEWAY, self.rules.texts.compressed);
        }
        if let Some(pairs) = &pairs {
            redact::headers(&mut headers, pairs);
            redact::reason(&mut reason, pairs);
        }
        let idle = self.rules.limits.idle_tunnel;
        let body = if upgraded {
            let upstream = body.into_upgraded();
            nanocode_platform::spawn(async move {
                if let (Some(c), Some(u)) = (client, upstream)
                    && let Ok(c) = c.await
                {
                    pipe(c, u, idle).await;
                }
                drop(slot);
            });
            Outgoing::Empty
        } else {
            strip_hop(&mut headers, false);
            if pairs.is_some() {
                headers.remove(header::CONTENT_LENGTH);
            }
            Outgoing::Stream(redact::body(body, pairs.unwrap_or_default(), idle))
        };
        let mut reply = Reply::new(status, body);
        reply.reason = reason;
        reply.headers = headers;
        reply
    }
}

fn text(status: StatusCode, message: &str) -> Reply {
    let mut r = Reply::new(status, Outgoing::Full(Bytes::from(format!("{message}\n"))));
    r.headers
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
    r
}

fn refuse(status: StatusCode, message: &str) -> Refusal {
    Box::new(text(status, message))
}

fn strip_hop(headers: &mut HeaderMap, upgrade: bool) {
    let listed: Vec<String> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|n| n.trim().to_ascii_lowercase())
        .filter(|n| !(upgrade && n == "upgrade"))
        .collect();
    for name in HOP.split(' ').map(str::to_owned).chain(listed) {
        if !(upgrade && name == "connection") {
            headers.remove(name.as_str());
        }
    }
}

fn outgoing(
    mut req: server::Request,
) -> Result<(Option<OnUpgrade>, server::Request, Option<u64>), Refusal> {
    let length = server::length(&req.headers);
    let keep_upgrade = req.headers.contains_key(header::UPGRADE);
    strip_hop(&mut req.headers, keep_upgrade);
    req.target = req
        .target
        .parse::<Uri>()
        .map_err(|error| {
            debug!(%error, "invalid request target");
            refuse(StatusCode::BAD_REQUEST, "Invalid request target.")
        })?
        .path_and_query()
        .map_or("/", |p| p.as_str())
        .to_owned();
    let upgrade = req.upgrade.take();
    Ok((upgrade, req, length))
}

fn credential(headers: &HeaderMap) -> Option<Credential> {
    let value = headers.get(header::PROXY_AUTHORIZATION)?.to_str().ok()?;
    let encoded = value
        .strip_prefix("Basic ")
        .or_else(|| value.strip_prefix("basic "))?;
    let decoded = String::from_utf8(STANDARD.decode(encoded.trim()).ok()?).ok()?;
    let (name, token) = decoded.split_once(':')?;
    (!name.is_empty() && !token.is_empty()).then(|| Credential {
        name: name.to_owned(),
        token: token.to_owned(),
    })
}

fn host_of(authority: &UriAuthority) -> String {
    authority
        .host()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase()
}

async fn socks(server: SocketAddr, host: &str, port: u16) -> io::Result<TcpStream> {
    let refused = |what: &str| io::Error::other(format!("SOCKS5 {what}"));
    let len = u8::try_from(host.len()).map_err(|_| refused("host too long"))?;
    let mut stream = TcpStream::connect(server).await?;
    stream.write_all(&[5, 1, 0]).await?;
    let mut choice = [0u8; 2];
    stream.read_exact(&mut choice).await?;
    if choice != [5, 0] {
        return Err(refused("server wants authentication"));
    }
    let mut req = vec![5, 1, 0, 3, len];
    req.extend_from_slice(host.as_bytes());
    req.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&req).await?;
    let mut reply = [0u8; 4];
    stream.read_exact(&mut reply).await?;
    if reply[..2] != [5, 0] {
        return Err(refused("connect failed"));
    }
    let addr = match reply[3] {
        1 => 4,
        4 => 16,
        3 => usize::from(stream.read_u8().await?),
        _ => return Err(refused("reply malformed")),
    };
    stream.read_exact(&mut vec![0u8; addr + 2]).await?;
    Ok(stream)
}

pub struct Allowlist {
    pub hosts: Vec<String>,
    pub private_hosts: Vec<String>,
    pub secrets: Vec<Secret>,
    pub tls: Arc<Tls>,
    pub tailnet: Option<SocketAddr>,
    pub refusal: fn(&str) -> String,
    pub limits: Limits,
}

pub struct Egress {
    port: u16,
    socket: Option<PathBuf>,
    log: Arc<Log>,
    task: JoinHandle<()>,
}

impl Drop for Egress {
    fn drop(&mut self) {
        self.task.abort();
        if let Some(socket) = &self.socket {
            std::fs::remove_file(socket).ok();
        }
    }
}

fn private_msg(host: &str) -> String {
    format!(
        "{host} resolves only to private, loopback, link-local or other special-purpose addresses, which this proxy does not reach."
    )
}

impl Egress {
    fn start<T, F, Fut>(
        port: u16,
        socket: Option<PathBuf>,
        mut allowlist: Allowlist,
        next: F,
    ) -> io::Result<Self>
    where
        T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = Option<(T, IpAddr)>> + Send + 'static,
    {
        allowlist
            .secrets
            .retain(|s| s.hosts.iter().any(|h| s.sets(h)));
        let grant = Grant {
            secrets: allowlist.secrets,
        };
        if let Some(path) = grant.invalid_path() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("a secret is scoped to {path:?}, which is not a path"),
            ));
        }
        let log: Arc<Log> = Arc::default();
        let rules = Rules {
            caching: Caching::default(),
            reporting: None,
            identity: Identity::Fixed(Credential {
                name: "sandbox".into(),
                token: String::new(),
            }),
            reach: Reach::Listed {
                hosts: allowlist.hosts,
                private_hosts: allowlist.private_hosts,
                tailnet: allowlist.tailnet,
            },
            passthrough: Vec::new(),
            injecting: Injecting::Set,
            intercept_port: None,
            texts: Texts {
                client: "sandbox",
                needs_credential: "",
                realm: "",
                unreachable: "",
                stale: "",
                private: private_msg,
                refused: allowlist.refusal,
                compressed: "The egress proxy refused a compressed or upgraded response to a request it added a secret to.",
            },
            limits: allowlist.limits,
        };
        let mut proxy = Proxy::new(Arc::new(Fixed(grant)), allowlist.tls, rules);
        proxy.log = Some(Arc::clone(&log));
        Ok(Self {
            port,
            socket,
            log,
            task: spawn_task(Arc::new(proxy).accept(next)),
        })
    }

    pub async fn tcp(allowlist: Allowlist) -> io::Result<Self> {
        let listener = Arc::new(TcpListener::bind(("127.0.0.1", 0)).await?);
        let port = listener.local_addr()?.port();
        Self::start(port, None, allowlist, move || {
            let l = Arc::clone(&listener);
            async move {
                let (s, _) = l.accept().await.ok()?;
                drop(s.set_nodelay(true));
                Some((s, LOCAL))
            }
        })
    }

    pub fn unix(path: &Path, allowlist: Allowlist) -> io::Result<Self> {
        std::fs::remove_file(path).ok();
        let listener = Arc::new(UnixListener::bind(path)?);
        Self::start(0, Some(path.to_owned()), allowlist, move || {
            let l = Arc::clone(&listener);
            async move { Some((l.accept().await.ok()?.0, LOCAL)) }
        })
    }

    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }

    #[must_use]
    pub fn denied(&self) -> Vec<String> {
        self.log.denied.get().as_ref().clone()
    }

    #[must_use]
    pub fn unreachable(&self) -> Vec<String> {
        self.log.unreachable.get().as_ref().clone()
    }
}
