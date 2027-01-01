pub mod blocking;
pub mod redirect;
mod request;
mod response;

use std::{
    collections::{BTreeMap, VecDeque},
    error::Error as StdError,
    fmt,
    future::Future,
    io,
    net::SocketAddr,
    path::PathBuf,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use crate::{
    connect::{self, Alpn, Identity, Proxy, ProxyScheme, Roots, RootsBuilder},
    types::{
        HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Version,
        header::{
            ACCEPT, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, Entry, HOST, LOCATION,
            PROXY_AUTHORIZATION, REFERER, TRANSFER_ENCODING, USER_AGENT,
        },
        impl_simple_error,
    },
    wire::{self, BodyReader, Connection, Framing, WireError},
};
use nanocode_bytes::Bytes;
use nanocode_io::ReadBuf;
use nanocode_platform::{Instant, now, timeout};
use nanocode_sync::{Atom, Slot, StreamExt};
use nanocode_url::Url;

use redirect::ActionKind;
pub use request::{Body, BoxError, ChunkStream, IntoUrl, Request, RequestBuilder, replace_headers};
use response::Incoming;
pub use response::{Response, ResponseStream};

pub type Result<T, E = Error> = std::result::Result<T, E>;
pub type Pending = Pin<Box<dyn Future<Output = Result<Response>> + Send>>;
pub type Connecting = Pin<Box<dyn Future<Output = io::Result<wire::Io>> + Send>>;

pub trait Connect: Send + Sync + 'static {
    fn connect(&self, host: &str, port: u16, secure: bool) -> Connecting;
}

const IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const ATTEMPTS_MAX: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ErrorKind {
    Builder,
    Request,
    Redirect,
    Status(StatusCode),
    Body,
    Decode,
}

pub struct Error {
    inner: Box<ErrorInner>,
}

struct ErrorInner {
    kind: ErrorKind,
    connect: bool,
    url: Option<Url>,
    source: Option<BoxError>,
}

pub struct TimedOut;
impl_simple_error!(TimedOut, "operation timed out");

struct BadScheme;
impl_simple_error!(BadScheme, "URL scheme is not allowed");

impl Error {
    fn new(kind: ErrorKind, source: Option<BoxError>) -> Self {
        Self {
            inner: Box::new(ErrorInner {
                kind,
                connect: false,
                url: None,
                source,
            }),
        }
    }

    pub(crate) fn builder(source: impl Into<BoxError>) -> Self {
        Self::new(ErrorKind::Builder, Some(source.into()))
    }

    pub(crate) fn request(source: impl Into<BoxError>) -> Self {
        Self::new(ErrorKind::Request, Some(source.into()))
    }

    pub(crate) fn connect(source: impl Into<BoxError>) -> Self {
        let mut e = Self::request(source);
        e.inner.connect = true;
        e
    }

    pub(crate) fn redirect(source: impl Into<BoxError>) -> Self {
        Self::new(ErrorKind::Redirect, Some(source.into()))
    }

    pub(crate) fn body(source: impl Into<BoxError>) -> Self {
        Self::new(ErrorKind::Body, Some(source.into()))
    }

    pub(crate) fn decode(source: impl Into<BoxError>) -> Self {
        Self::new(ErrorKind::Decode, Some(source.into()))
    }

    pub(crate) fn for_status(status: StatusCode, url: Url) -> Self {
        Self::new(ErrorKind::Status(status), None).with_url(url)
    }

    pub(crate) fn timed_out() -> Self {
        Self::request(TimedOut)
    }

    #[must_use]
    pub fn with_url(mut self, url: Url) -> Self {
        self.inner.url = Some(url);
        self
    }

    #[must_use]
    pub fn without_url(mut self) -> Self {
        self.inner.url = None;
        self
    }

    #[must_use]
    pub fn url(&self) -> Option<&Url> {
        self.inner.url.as_ref()
    }

    pub fn url_mut(&mut self) -> Option<&mut Url> {
        self.inner.url.as_mut()
    }

    #[must_use]
    pub fn is_builder(&self) -> bool {
        self.inner.kind == ErrorKind::Builder
    }

    #[must_use]
    pub fn is_redirect(&self) -> bool {
        self.inner.kind == ErrorKind::Redirect
    }

    #[must_use]
    pub fn is_status(&self) -> bool {
        matches!(self.inner.kind, ErrorKind::Status(_))
    }

    #[must_use]
    pub fn is_request(&self) -> bool {
        self.inner.kind == ErrorKind::Request
    }

    #[must_use]
    pub fn is_connect(&self) -> bool {
        self.inner.connect
    }

    #[must_use]
    pub fn is_body(&self) -> bool {
        self.inner.kind == ErrorKind::Body
    }

    #[must_use]
    pub fn is_decode(&self) -> bool {
        self.inner.kind == ErrorKind::Decode
    }

    #[must_use]
    pub fn is_timeout(&self) -> bool {
        let mut source = self.source();
        while let Some(e) = source {
            if e.is::<TimedOut>()
                || e.downcast_ref::<io::Error>()
                    .is_some_and(|io| io.kind() == io::ErrorKind::TimedOut)
            {
                return true;
            }
            source = e.source();
        }
        false
    }

    #[must_use]
    pub fn status(&self) -> Option<StatusCode> {
        match self.inner.kind {
            ErrorKind::Status(status) => Some(status),
            _ => None,
        }
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("nanocode_http::Error");
        s.field("kind", &self.inner.kind);
        if let Some(url) = &self.inner.url {
            s.field("url", &url.as_str());
        }
        if let Some(source) = &self.inner.source {
            s.field("source", source);
        }
        s.finish()
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.inner.kind {
            ErrorKind::Builder => f.write_str("builder error")?,
            ErrorKind::Request => f.write_str("error sending request")?,
            ErrorKind::Body => f.write_str("request or response body error")?,
            ErrorKind::Decode => f.write_str("error decoding response body")?,
            ErrorKind::Redirect => f.write_str("error following redirect")?,
            ErrorKind::Status(status) => {
                let prefix = if status.is_client_error() {
                    "HTTP status client error"
                } else {
                    "HTTP status server error"
                };
                write!(f, "{prefix} ({status})")?;
            }
        }
        if let Some(url) = &self.inner.url {
            write!(f, " for url ({url})")?;
        }
        Ok(())
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.inner
            .source
            .as_deref()
            .map(|s| s as &(dyn StdError + 'static))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Key {
    secure: bool,
    host: String,
    port: u16,
    proxy: Option<String>,
}

#[derive(Clone)]
struct Idle {
    connection: Arc<Slot<Connection>>,
    since: Instant,
}

pub(crate) struct Pool {
    idle: Atom<BTreeMap<Key, Vec<Idle>>>,
    max_per_host: usize,
    timeout: Option<Duration>,
}

impl Pool {
    fn new(max_per_host: usize, timeout: Option<Duration>) -> Self {
        Self {
            idle: Atom::default(),
            max_per_host,
            timeout,
        }
    }

    fn checkout(&self, key: &Key) -> Option<Connection> {
        loop {
            let now = now();
            let found = self.idle.update(|idle| {
                let list = idle.get_mut(key)?;
                list.retain(|e| self.timeout.is_none_or(|t| now.duration_since(e.since) < t));
                let found = list.pop();
                if list.is_empty() {
                    idle.remove(key);
                }
                found
            })?;
            if let Some(mut conn) = found.connection.take()
                && conn.unread().is_empty()
                && is_open(&mut conn)
            {
                return Some(conn);
            }
        }
    }

    pub(crate) fn checkin(&self, key: Key, connection: Connection) {
        if self.max_per_host == 0 || self.timeout.is_some_and(|t| t.is_zero()) {
            return;
        }
        let entry = Idle {
            connection: Arc::new(Slot::new(Some(connection))),
            since: now(),
        };
        self.idle.update(|idle| {
            let list = idle.entry(key.clone()).or_default();
            if list.len() < self.max_per_host {
                list.push(entry.clone());
            }
        });
    }
}

fn is_open(connection: &mut Connection) -> bool {
    let mut probe = [0u8; 1];
    let mut buf = ReadBuf::new(&mut probe);
    let mut cx = Context::from_waker(std::task::Waker::noop());
    matches!(
        nanocode_io::AsyncRead::poll_read(Pin::new(connection.io_mut()), &mut cx, &mut buf),
        Poll::Pending
    )
}

async fn timeout_at<F: Future>(
    deadline: Instant,
    future: F,
) -> std::result::Result<F::Output, nanocode_platform::Elapsed> {
    timeout(deadline.saturating_duration_since(now()), future).await
}

struct Config {
    headers: HeaderMap,
    http1_header_order: Vec<(HeaderName, String)>,
    redirect: redirect::Policy,
    referer: bool,
    timeout: Option<Duration>,
    connect_timeout: Option<Duration>,
    read_timeout: Option<Duration>,
    head_timeout: Option<Duration>,
    proxies: bool,
    https_only: bool,
    resolved: Vec<(String, Vec<SocketAddr>)>,
    connector: Option<Arc<dyn Connect>>,
}

struct Inner {
    config: Config,
    roots: Option<Arc<Roots>>,
    pool: Arc<Pool>,
}

#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

#[must_use]
pub struct ClientBuilder {
    config: Config,
    idle_per_host_max: usize,
    idle_timeout: Option<Duration>,
    roots: RootsBuilder,
    error: Option<Error>,
}

impl Default for ClientBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientBuilder {
    pub fn new() -> Self {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("*/*"));
        Self {
            config: Config {
                headers,
                http1_header_order: Vec::new(),
                redirect: redirect::Policy::default(),
                referer: true,
                timeout: None,
                connect_timeout: None,
                read_timeout: None,
                head_timeout: None,
                proxies: true,
                https_only: false,
                resolved: Vec::new(),
                connector: None,
            },
            idle_per_host_max: usize::MAX,
            idle_timeout: Some(IDLE_TIMEOUT),
            roots: RootsBuilder::default(),
            error: None,
        }
    }

    pub fn build(self) -> Result<Client> {
        if let Some(error) = self.error {
            return Err(error);
        }
        let roots = self.roots.build().map_err(Error::builder)?;
        Ok(Client {
            inner: Arc::new(Inner {
                config: self.config,
                roots,
                pool: Arc::new(Pool::new(self.idle_per_host_max, self.idle_timeout)),
            }),
        })
    }

    pub fn default_headers(mut self, headers: HeaderMap) -> Self {
        for (key, value) in &headers {
            self.config.headers.insert(key, value.clone());
        }
        self
    }

    pub fn http1_header_order<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut order = Vec::new();
        for name in names {
            let name = name.as_ref();
            let parsed = match HeaderName::from_bytes(name.as_bytes()) {
                Ok(p) => p,
                Err(e) => {
                    self.error.get_or_insert_with(|| Error::builder(e));
                    return self;
                }
            };
            if order.iter().any(|(existing, _)| *existing == parsed) {
                self.error.get_or_insert_with(|| {
                    Error::builder(connect::invalid_input(format!(
                        "duplicate HTTP/1 header name {name:?}"
                    )))
                });
                return self;
            }
            order.push((parsed, name.to_owned()));
        }
        self.config.http1_header_order = order;
        self
    }

    pub fn user_agent<V>(mut self, value: V) -> Self
    where
        HeaderValue: TryFrom<V>,
        <HeaderValue as TryFrom<V>>::Error: Into<crate::types::Error>,
    {
        match HeaderValue::try_from(value) {
            Ok(v) => {
                self.config.headers.insert(USER_AGENT, v);
            }
            Err(e) => self.error = Some(Error::builder(e.into())),
        }
        self
    }

    pub const fn timeout(mut self, timeout: Duration) -> Self {
        self.config.timeout = Some(timeout);
        self
    }

    pub const fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.config.connect_timeout = Some(timeout);
        self
    }

    pub const fn read_timeout(mut self, timeout: Duration) -> Self {
        self.config.read_timeout = Some(timeout);
        self
    }

    pub const fn head_timeout(mut self, timeout: Duration) -> Self {
        self.config.head_timeout = Some(timeout);
        self
    }

    pub fn redirect(mut self, policy: redirect::Policy) -> Self {
        self.config.redirect = policy;
        self
    }

    pub const fn referer(mut self, enable: bool) -> Self {
        self.config.referer = enable;
        self
    }

    pub const fn https_only(mut self, enabled: bool) -> Self {
        self.config.https_only = enabled;
        self
    }

    pub const fn no_proxy(mut self) -> Self {
        self.config.proxies = false;
        self
    }

    pub const fn pool_max_idle_per_host(mut self, max: usize) -> Self {
        self.idle_per_host_max = max;
        self
    }

    pub fn pool_idle_timeout<D: Into<Option<Duration>>>(mut self, timeout: D) -> Self {
        self.idle_timeout = timeout.into();
        self
    }

    pub fn connector(mut self, connector: impl Connect) -> Self {
        self.config.connector = Some(Arc::new(connector));
        self
    }

    pub const fn tls_built_in_root_certs(mut self, enabled: bool) -> Self {
        self.roots.built_in(enabled);
        self
    }

    pub fn add_root_certificates_pem(mut self, pem: &[u8]) -> Self {
        if let Err(e) = self.roots.add_pem(pem) {
            self.error.get_or_insert(Error::builder(e));
        }
        self
    }

    pub fn add_root_certificates_pem_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.roots.add_pem_file(path.into());
        self
    }

    pub fn identity_pem(mut self, certificate_pem: &[u8], key_pem: &[u8]) -> Self {
        match Identity::from_pem(certificate_pem, key_pem) {
            Ok(id) => self.roots.identity(id),
            Err(e) => {
                self.error.get_or_insert(Error::builder(e));
            }
        }
        self
    }

    pub fn resolve(self, domain: &str, address: SocketAddr) -> Self {
        self.resolve_to_addrs(domain, &[address])
    }

    pub fn resolve_to_addrs(mut self, domain: &str, addresses: &[SocketAddr]) -> Self {
        self.config
            .resolved
            .push((domain.to_ascii_lowercase(), addresses.to_vec()));
        self
    }
}

impl Default for Client {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("default_headers", &self.inner.config.headers)
            .field("redirect", &self.inner.config.redirect)
            .field("timeout", &self.inner.config.timeout)
            .finish_non_exhaustive()
    }
}

struct Outgoing {
    started: Url,
    method: Method,
    url: Url,
    headers: HeaderMap,
    deadline: Option<Instant>,
}

impl Client {
    #[must_use]
    pub fn new() -> Self {
        ClientBuilder::new()
            .build()
            .expect("the default HTTP client builds")
    }

    pub fn builder() -> ClientBuilder {
        ClientBuilder::new()
    }

    pub fn get<U: IntoUrl>(&self, url: U) -> RequestBuilder {
        self.request(Method::GET, url)
    }

    pub fn post<U: IntoUrl>(&self, url: U) -> RequestBuilder {
        self.request(Method::POST, url)
    }

    pub fn put<U: IntoUrl>(&self, url: U) -> RequestBuilder {
        self.request(Method::PUT, url)
    }

    pub fn patch<U: IntoUrl>(&self, url: U) -> RequestBuilder {
        self.request(Method::PATCH, url)
    }

    pub fn delete<U: IntoUrl>(&self, url: U) -> RequestBuilder {
        self.request(Method::DELETE, url)
    }

    pub fn head<U: IntoUrl>(&self, url: U) -> RequestBuilder {
        self.request(Method::HEAD, url)
    }

    pub fn request<U: IntoUrl>(&self, method: Method, url: U) -> RequestBuilder {
        RequestBuilder::new(
            self.clone(),
            url.into_url().map(|u| Request::new(method, u)),
        )
    }

    pub fn execute(&self, request: Request) -> Pending {
        let client = self.clone();
        Box::pin(async move { client.run(request).await })
    }

    pub fn preconnect<U: IntoUrl>(
        &self,
        url: U,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send>> {
        let client = self.clone();
        let url = url.into_url();
        Box::pin(async move {
            let (key, proxy) = client.destination(&url?)?;
            let conn = match client.inner.pool.checkout(&key) {
                Some(conn) => conn,
                None => client.connect(&key, proxy.as_ref()).await?,
            };
            client.inner.pool.checkin(key, conn);
            Ok(())
        })
    }

    fn destination(&self, url: &Url) -> Result<(Key, Option<Proxy>)> {
        let cfg = &self.inner.config;
        let secure = match url.scheme() {
            "https" => true,
            "http" if !cfg.https_only => false,
            _ => return Err(Error::builder(BadScheme)),
        };
        let host = url
            .host_str()
            .ok_or_else(|| Error::builder("URL has no host"))?
            .to_owned();
        let port = url
            .port_or_known_default()
            .ok_or_else(|| Error::builder("URL has no port"))?;
        let proxy = if cfg.proxies {
            Proxy::from_env(&host, port, secure).map_err(Error::builder)?
        } else {
            None
        };
        let key = Key {
            secure,
            host,
            port,
            proxy: proxy.as_ref().map(Proxy::authority),
        };
        Ok((key, proxy))
    }

    async fn run(&self, request: Request) -> Result<Response> {
        let (method, url, mut headers, body, timeout) = request.into_parts();
        for (key, value) in &self.inner.config.headers {
            if let Entry::Vacant(entry) = headers.entry(key) {
                entry.insert(value.clone());
            }
        }
        let deadline = timeout.or(self.inner.config.timeout).map(|t| now() + t);
        let started = url.clone();
        let outgoing = Outgoing {
            started: started.clone(),
            method,
            url,
            headers,
            deadline,
        };
        let follow = self.follow(outgoing, body.unwrap_or_default());
        match deadline {
            Some(deadline) => timeout_at(deadline, follow)
                .await
                .unwrap_or_else(|_| Err(Error::timed_out().with_url(started))),
            None => follow.await,
        }
    }

    async fn follow(&self, mut outgoing: Outgoing, mut body: Body) -> Result<Response> {
        let cfg = &self.inner.config;
        let mut previous: Vec<Url> = Vec::new();
        let mut headers = outgoing.headers.clone();
        loop {
            let replay = body.try_clone();
            let response = self
                .send(&outgoing, headers, body)
                .await
                .map_err(|e| e.with_url(outgoing.started.clone()))?;
            if !cfg.redirect.follows() {
                return Ok(response);
            }
            let status = response.status();
            let next = match status {
                StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND
                    if outgoing.method == Method::POST =>
                {
                    outgoing.method = Method::GET;
                    drop_payload_headers(&mut outgoing.headers);
                    Some(Body::empty())
                }
                StatusCode::SEE_OTHER => {
                    if outgoing.method != Method::HEAD {
                        outgoing.method = Method::GET;
                    }
                    drop_payload_headers(&mut outgoing.headers);
                    Some(Body::empty())
                }
                StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT => replay,
                _ => return Ok(response),
            };
            let Some(next) = next else {
                return Ok(response);
            };
            let Some(mut location) = response
                .headers()
                .get(LOCATION)
                .and_then(|l| l.to_str().ok())
                .and_then(|l| outgoing.url.join(l).ok())
            else {
                return Ok(response);
            };
            location.set_fragment(None);
            previous.push(outgoing.url.clone());
            match cfg.redirect.check(status, &location, &previous) {
                ActionKind::Follow => {}
                ActionKind::Stop => return Ok(response),
                ActionKind::Error(e) => return Err(Error::redirect(e).with_url(outgoing.url)),
            }
            if !matches!(location.scheme(), "http" | "https") {
                return Err(Error::builder(BadScheme).with_url(location));
            }
            if cfg.https_only && location.scheme() != "https" {
                return Err(Error::redirect(BadScheme).with_url(location));
            }
            headers = outgoing.headers.clone();
            remove_sensitive_headers(&mut headers, &location, &previous);
            if !crate::sim::mutated(crate::sim::Mutation::RedirectResetsHeaders) {
                outgoing.headers.clone_from(&headers);
            }
            if cfg.referer
                && let Some(referer) = make_referer(&location, &outgoing.url)
            {
                headers.insert(REFERER, referer);
            }
            outgoing.url = location;
            body = next;
        }
    }

    async fn send(
        &self,
        outgoing: &Outgoing,
        mut headers: HeaderMap,
        body: Body,
    ) -> Result<Response> {
        let cfg = &self.inner.config;
        let url = &outgoing.url;
        let (key, proxy) = self.destination(url)?;
        let forwards = !key.secure
            && proxy
                .as_ref()
                .is_some_and(|p| matches!(p.scheme, ProxyScheme::Http | ProxyScheme::Https));
        if forwards
            && let Some(auth) = proxy.as_ref().and_then(|p| p.auth.as_ref())
            && !headers.contains_key(PROXY_AUTHORIZATION)
        {
            let mut value = HeaderValue::from_str(&auth.basic()).map_err(Error::builder)?;
            value.set_sensitive(true);
            headers.insert(PROXY_AUTHORIZATION, value);
        }
        let target = if forwards {
            absolute_form(url, &key.host)
        } else {
            origin_form(url)
        };
        if let Entry::Vacant(entry) = headers.entry(HOST) {
            let value = match url.port() {
                Some(port) => format!("{}:{port}", key.host),
                None => key.host.clone(),
            };
            entry.insert(HeaderValue::from_str(&value).map_err(Error::builder)?);
        }
        let mut body = Payload::new(body, &outgoing.method, &mut headers);
        let head = wire::request_head_with_order(
            &outgoing.method,
            &target,
            &headers,
            &cfg.http1_header_order,
        );
        let reusable = wire::keeps_alive(Version::HTTP_11, &headers);
        let idempotent = outgoing.method.is_idempotent();
        for attempt in 1..=ATTEMPTS_MAX {
            let pooled = (attempt == 1)
                .then(|| self.inner.pool.checkout(&key))
                .flatten();
            let reused = pooled.is_some();
            let mut conn = match pooled {
                Some(conn) => conn,
                None => self.connect(&key, proxy.as_ref()).await?,
            };
            let retry = attempt < ATTEMPTS_MAX && reused && body.replayable();
            let written = match body.write(&mut conn, &head).await {
                Ok(()) => None,
                Err(e) if retry && !e.is_body() => continue,
                Err(e) if e.is_body() => return Err(e),
                Err(e) => Some(e),
            };
            let head = match (
                self.response_head(&mut conn, outgoing.deadline).await,
                written,
            ) {
                (Ok(head), _) => head,
                (Err(_), Some(e)) => return Err(e),
                (Err(WireError::Closed { partial: false }), None) if retry && idempotent => {
                    continue;
                }
                (Err(e), None) => return Err(Error::request(e)),
            };
            let framing = wire::response_framing(&outgoing.method, head.status, &head.headers)
                .map_err(Error::request)?;
            let upgraded = head.status == StatusCode::SWITCHING_PROTOCOLS
                || (outgoing.method == Method::CONNECT && head.status.is_success());
            let keep = reusable
                && !upgraded
                && framing != Framing::Close
                && wire::keeps_alive(head.version, &head.headers);
            let incoming = Incoming {
                reader: BodyReader::new(conn, framing),
                reuse: keep.then(|| (Arc::clone(&self.inner.pool), key.clone())),
                deadline: outgoing.deadline,
                read_timeout: cfg.read_timeout,
                buffered: VecDeque::new(),
                failed: None,
            };
            return Ok(Response::incoming(
                head.status,
                head.version,
                head.headers,
                url.clone(),
                incoming,
            ));
        }
        unreachable!("the last attempt returns")
    }

    async fn connect(&self, key: &Key, proxy: Option<&Proxy>) -> Result<Connection> {
        let cfg = &self.inner.config;
        let resolved: Vec<SocketAddr> = cfg
            .resolved
            .iter()
            .find(|(domain, _)| domain.eq_ignore_ascii_case(&key.host))
            .map(|(_, addrs)| {
                addrs
                    .iter()
                    .map(|a| {
                        if a.port() == 0 {
                            SocketAddr::new(a.ip(), key.port)
                        } else {
                            *a
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        let ua = cfg.headers.get(USER_AGENT).and_then(|v| v.to_str().ok());
        let connecting: Pin<Box<dyn Future<Output = io::Result<wire::Io>> + Send + '_>> =
            match &cfg.connector {
                Some(connector) => connector.connect(&key.host, key.port, key.secure),
                None => Box::pin(async move {
                    let roots = match &self.inner.roots {
                        Some(roots) => Some(roots.configs().await?),
                        None => None,
                    };
                    let target = connect::Handshake {
                        alpn: Alpn::Http1,
                        roots: roots.as_deref(),
                    };
                    connect::stream_with(
                        &key.host, key.port, key.secure, proxy, &resolved, ua, target,
                    )
                    .await
                }),
            };
        let stream = match cfg.connect_timeout {
            Some(limit) => timeout(limit, connecting)
                .await
                .map_err(|_| Error::connect(TimedOut))?,
            None => connecting.await,
        }
        .map_err(Error::connect)?;
        Ok(Connection::new(stream))
    }

    async fn response_head(
        &self,
        connection: &mut Connection,
        deadline: Option<Instant>,
    ) -> std::result::Result<wire::ResponseHead, WireError> {
        let cfg = &self.inner.config;
        loop {
            let read = connection.response_head();
            let head = match cfg.head_timeout.or(cfg.read_timeout) {
                Some(limit) => {
                    let limit = now() + limit;
                    let limit = deadline.map_or(limit, |d| d.min(limit));
                    timeout_at(limit, read).await.map_err(|_| {
                        WireError::Io(io::Error::new(io::ErrorKind::TimedOut, TimedOut))
                    })?
                }
                None => read.await,
            }?;
            if !head.status.is_informational() || head.status == StatusCode::SWITCHING_PROTOCOLS {
                return Ok(head);
            }
        }
    }
}

enum Encoding {
    Length,
    Chunked,
    Skip,
}

struct Payload {
    body: request::BodyParts,
    encoding: Encoding,
    declared: Option<u64>,
    sent: bool,
}

impl Payload {
    fn new(body: Body, method: &Method, headers: &mut HeaderMap) -> Self {
        let body = body.into_parts();
        let declared = wire::content_length_header(headers);
        let chunked = headers.contains_key(TRANSFER_ENCODING);
        let length = match &body {
            request::BodyParts::Bytes(b) => Some(b.len() as u64),
            request::BodyParts::Source(s) => Some(s.length()),
            request::BodyParts::Stream(_, l) => *l,
        };
        let encoding = match (&body, length) {
            (request::BodyParts::Bytes(_) | request::BodyParts::Source(_), Some(0)) => {
                headers.remove(TRANSFER_ENCODING);
                Encoding::Skip
            }
            _ if chunked => Encoding::Chunked,
            _ if declared.is_some() => Encoding::Length,
            (_, Some(len)) => {
                headers.insert(CONTENT_LENGTH, HeaderValue::from(len));
                Encoding::Length
            }
            _ if matches!(*method, Method::GET | Method::HEAD | Method::CONNECT) => Encoding::Skip,
            _ => {
                headers.insert(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
                Encoding::Chunked
            }
        };
        let declared = matches!(encoding, Encoding::Length)
            .then(|| declared.or(length))
            .flatten();
        Self {
            body,
            encoding,
            declared,
            sent: false,
        }
    }

    const fn replayable(&self) -> bool {
        matches!(
            self.body,
            request::BodyParts::Bytes(_) | request::BodyParts::Source(_)
        )
    }

    async fn write(&mut self, connection: &mut Connection, head: &[u8]) -> Result<()> {
        assert!(!self.sent || self.replayable());
        self.sent = true;
        let written = match (&mut self.body, &self.encoding) {
            (_, Encoding::Skip) => connection.write_all(head).await,
            (request::BodyParts::Bytes(bytes), Encoding::Length) => {
                if self.declared != Some(bytes.len() as u64) {
                    return Err(Error::body("body length differs from content-length"));
                }
                connection
                    .write_all_vectored(&mut [io::IoSlice::new(head), io::IoSlice::new(bytes)])
                    .await
            }
            (request::BodyParts::Bytes(bytes), Encoding::Chunked) => {
                let mut msg = head.to_vec();
                msg.extend_from_slice(&wire::chunk(bytes));
                msg.extend_from_slice(wire::LAST_CHUNK);
                connection.write_all(&msg).await
            }
            (request::BodyParts::Source(source), encoding) => {
                let chunks = source.open().map(|c| c.map_err(Error::body));
                return write_chunks(
                    connection,
                    head,
                    chunks,
                    matches!(encoding, Encoding::Chunked),
                    self.declared,
                )
                .await;
            }
            (request::BodyParts::Stream(stream, _), encoding) => {
                let chunks = stream.map(|c| c.map_err(Error::body));
                return write_chunks(
                    connection,
                    head,
                    chunks,
                    matches!(encoding, Encoding::Chunked),
                    self.declared,
                )
                .await;
            }
        };
        written.map_err(Error::request)?;
        connection.flush().await.map_err(Error::request)
    }
}

async fn write_chunks(
    connection: &mut Connection,
    head: &[u8],
    chunks: impl nanocode_sync::Stream<Item = Result<Bytes>>,
    chunked: bool,
    declared: Option<u64>,
) -> Result<()> {
    assert!(chunked ^ declared.is_some());
    let mut chunks = std::pin::pin!(chunks);
    let mut head = Some(head);
    let mut total = 0u64;
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk?;
        if chunk.is_empty() {
            continue;
        }
        total += chunk.len() as u64;
        if declared.is_some_and(|d| total > d) {
            return Err(Error::body("body length differs from content-length"));
        }
        let framed = if chunked {
            wire::chunk(&chunk)
        } else {
            Vec::new()
        };
        let payload = if chunked { &framed[..] } else { &chunk[..] };
        let pending = head.take().unwrap_or_default();
        connection
            .write_all_vectored(&mut [io::IoSlice::new(pending), io::IoSlice::new(payload)])
            .await
            .map_err(Error::request)?;
    }
    if let Some(head) = head {
        connection.write_all(head).await.map_err(Error::request)?;
    }
    if !chunked && declared != Some(total) {
        return Err(Error::body("body length differs from content-length"));
    }
    if chunked {
        connection
            .write_all(wire::LAST_CHUNK)
            .await
            .map_err(Error::request)?;
    }
    connection.flush().await.map_err(Error::request)
}

fn origin_form(url: &Url) -> String {
    let path = if url.path().is_empty() {
        "/"
    } else {
        url.path()
    };
    match url.query() {
        Some(q) => format!("{path}?{q}"),
        None => path.to_owned(),
    }
}

fn absolute_form(url: &Url, host: &str) -> String {
    let authority = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    format!("{}://{authority}{}", url.scheme(), origin_form(url))
}

fn drop_payload_headers(headers: &mut HeaderMap) {
    for name in [
        CONTENT_TYPE,
        CONTENT_LENGTH,
        CONTENT_ENCODING,
        TRANSFER_ENCODING,
    ] {
        headers.remove(name);
    }
}

fn remove_sensitive_headers(headers: &mut HeaderMap, next: &Url, previous: &[Url]) {
    let Some(prev) = previous.last() else {
        return;
    };
    if next.host_str() != prev.host_str()
        || next.port_or_known_default() != prev.port_or_known_default()
        || next.scheme() != prev.scheme()
    {
        for name in [
            "authorization",
            "cookie",
            "cookie2",
            "proxy-authorization",
            "www-authenticate",
            "x-api-key",
            "x-goog-api-key",
        ] {
            headers.remove(name);
        }
    }
}

fn make_referer(next: &Url, previous: &Url) -> Option<HeaderValue> {
    if next.scheme() == "http" && previous.scheme() == "https" {
        return None;
    }
    let mut referer = previous.clone();
    referer.set_username("").ok()?;
    referer.set_password(None).ok()?;
    referer.set_fragment(None);
    referer.as_str().parse().ok()
}
