use std::{fmt, future::Future, pin::Pin, sync::Arc};

use crate::types::{HeaderMap, Method, StatusCode};
use nanocode_bytes::Bytes;
use nanocode_platform::{MaybeSend, MaybeSync};
use nanocode_sync::{Stream, StreamExt};

#[cfg(not(target_family = "wasm"))]
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
#[cfg(target_family = "wasm")]
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

#[cfg(not(target_family = "wasm"))]
pub type Body = Pin<Box<dyn Stream<Item = Result<Vec<u8>, Error>> + Send>>;
#[cfg(target_family = "wasm")]
pub type Body = Pin<Box<dyn Stream<Item = Result<Vec<u8>, Error>>>>;

#[cfg(not(target_family = "wasm"))]
pub type BodyChunks = Pin<Box<dyn Stream<Item = Result<Bytes, Error>> + Send>>;
#[cfg(target_family = "wasm")]
pub type BodyChunks = Pin<Box<dyn Stream<Item = Result<Bytes, Error>>>>;

#[cfg(not(target_family = "wasm"))]
pub type BodyParts = Pin<Box<dyn Stream<Item = Result<BodyPart, Error>> + Send>>;
#[cfg(target_family = "wasm")]
pub type BodyParts = Pin<Box<dyn Stream<Item = Result<BodyPart, Error>>>>;

pub trait Layer: Send + Sync + 'static {
    fn send<'a>(
        &'a self,
        request: Request,
        next: Next<'a>,
    ) -> BoxFuture<'a, Result<Response, Error>>;
}

pub trait Sender: Send + Sync {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, Error>>;
}

#[derive(Clone, Copy)]
pub struct Next<'a> {
    sender: &'a dyn Sender,
}

impl<'a> Next<'a> {
    #[must_use]
    pub const fn new(sender: &'a dyn Sender) -> Self {
        Self { sender }
    }

    pub fn send(self, request: Request) -> BoxFuture<'a, Result<Response, Error>> {
        self.sender.send(request)
    }
}

#[derive(Clone, Debug)]
pub struct Request {
    pub method: Method,
    pub url: String,
    pub headers: HeaderMap,
    pub body: RequestBody,
}

pub struct Response {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Body,
    events: Option<Box<dyn EventHook>>,
}

impl Response {
    #[must_use]
    pub fn new(status: StatusCode, headers: HeaderMap, body: Body) -> Self {
        Self {
            status,
            headers,
            body,
            events: None,
        }
    }

    #[must_use]
    pub fn with_events(mut self, events: impl EventHook) -> Self {
        self.events = Some(Box::new(events));
        self
    }

    pub fn take_events(&mut self) -> Option<Box<dyn EventHook>> {
        self.events.take()
    }

    pub fn into_parts(self) -> (StatusCode, HeaderMap, Body, Option<Box<dyn EventHook>>) {
        (self.status, self.headers, self.body, self.events)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Event<'a> {
    pub name: Option<&'a str>,
    pub data: &'a str,
}

pub trait EventHook: Send + 'static {
    fn event(&mut self, event: Event<'_>) -> Option<BoxFuture<'static, Result<(), Error>>>;
}

#[derive(Clone, Debug)]
pub struct Error {
    detail: String,
    retryable: bool,
    timeout: bool,
    unsent: bool,
    interrupted: bool,
}

impl Error {
    #[must_use]
    pub fn new(detail: impl Into<String>) -> Self {
        Self {
            detail: detail.into(),
            retryable: false,
            timeout: false,
            unsent: false,
            interrupted: false,
        }
    }

    #[must_use]
    pub const fn retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    #[must_use]
    pub const fn timeout(mut self, timeout: bool) -> Self {
        self.timeout = timeout;
        self
    }

    #[must_use]
    pub const fn unsent(mut self, unsent: bool) -> Self {
        self.unsent = unsent;
        self
    }

    #[must_use]
    pub const fn interrupted(mut self, interrupted: bool) -> Self {
        self.interrupted = interrupted;
        self
    }

    #[must_use]
    pub fn detail(&self) -> &str {
        &self.detail
    }

    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        self.retryable
    }

    #[must_use]
    pub const fn is_timeout(&self) -> bool {
        self.timeout
    }

    #[must_use]
    pub const fn is_unsent(&self) -> bool {
        self.unsent
    }

    #[must_use]
    pub fn is_interrupted(&self) -> bool {
        self.interrupted && !crate::sim::mutated(crate::sim::Mutation::InterruptIgnored)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for Error {}

#[derive(Clone, Debug)]
pub struct BodyPart {
    pub bytes: Bytes,
    pub cache_id: Option<u64>,
}

pub trait BodySource: MaybeSend + MaybeSync + 'static {
    fn length(&self) -> u64;
    fn open(&self) -> BodyChunks;

    fn open_parts(&self) -> BodyParts {
        Box::pin(self.open().map(|c| {
            c.map(|bytes| BodyPart {
                bytes,
                cache_id: None,
            })
        }))
    }
}

#[derive(Clone)]
pub struct RequestBody(BodyKind);

#[derive(Clone)]
enum BodyKind {
    Bytes(Bytes),
    Source(Arc<dyn BodySource>),
}

impl RequestBody {
    #[must_use]
    pub const fn new() -> Self {
        Self(BodyKind::Bytes(Bytes::new()))
    }

    pub fn source(source: impl BodySource) -> Self {
        Self(BodyKind::Source(Arc::new(source)))
    }

    #[must_use]
    pub fn shared(source: Arc<dyn BodySource>) -> Self {
        Self(BodyKind::Source(source))
    }

    #[must_use]
    pub fn length(&self) -> u64 {
        match &self.0 {
            BodyKind::Bytes(b) => b.len() as u64,
            BodyKind::Source(s) => s.length(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.length() == 0
    }

    #[must_use]
    pub const fn as_bytes(&self) -> Option<&Bytes> {
        match &self.0 {
            BodyKind::Bytes(b) => Some(b),
            BodyKind::Source(_) => None,
        }
    }

    #[must_use]
    pub fn open(&self) -> BodyChunks {
        match &self.0 {
            BodyKind::Bytes(b) => Box::pin(nanocode_sync::stream::iter(
                (!b.is_empty()).then(|| Ok(b.clone())),
            )),
            BodyKind::Source(s) => s.open(),
        }
    }

    #[must_use]
    pub fn open_parts(&self) -> BodyParts {
        match &self.0 {
            BodyKind::Bytes(b) => {
                Box::pin(nanocode_sync::stream::iter((!b.is_empty()).then(|| {
                    Ok(BodyPart {
                        bytes: b.clone(),
                        cache_id: None,
                    })
                })))
            }
            BodyKind::Source(s) => s.open_parts(),
        }
    }

    pub async fn collect(&self) -> Result<Bytes, Error> {
        if let BodyKind::Bytes(b) = &self.0 {
            return Ok(b.clone());
        }
        let length = self.length();
        let cap = usize::try_from(length)
            .map_err(|e| Error::new(format!("a {length}-byte request body: {e}")))?;
        let mut out = Vec::with_capacity(cap);
        let mut chunks = self.open();
        while let Some(chunk) = chunks.next().await {
            out.extend_from_slice(&chunk?);
            if out.len() > cap {
                return Err(Error::new(format!(
                    "the request body source yielded more than its {length} bytes"
                ))
                .unsent(true));
            }
        }
        if out.len() != cap {
            return Err(short(length, out.len() as u64));
        }
        Ok(out.into())
    }

    pub async fn head(&self, bytes_max: u64) -> Result<Bytes, Error> {
        let length = self.length();
        let wanted = usize::try_from(bytes_max.min(length))
            .map_err(|e| Error::new(format!("a {length}-byte request body: {e}")))?;
        if let BodyKind::Bytes(b) = &self.0 {
            return Ok(b.slice(..wanted));
        }
        let mut head = Vec::with_capacity(wanted);
        let mut chunks = self.open();
        while head.len() < wanted {
            let chunk = chunks
                .next()
                .await
                .ok_or_else(|| short(length, head.len() as u64))??;
            let room = wanted - head.len();
            head.extend_from_slice(chunk.get(..room).unwrap_or(&chunk));
        }
        Ok(head.into())
    }
}

fn short(length: u64, read: u64) -> Error {
    Error::new(format!(
        "the request body source ended after {read} of its {length} bytes"
    ))
    .unsent(true)
}

impl Default for RequestBody {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for RequestBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            BodyKind::Bytes(b) => f.debug_tuple("RequestBody").field(&b.len()).finish(),
            BodyKind::Source(s) => f
                .debug_struct("RequestBody")
                .field("source", &s.length())
                .finish(),
        }
    }
}

impl From<Bytes> for RequestBody {
    fn from(bytes: Bytes) -> Self {
        Self(BodyKind::Bytes(bytes))
    }
}
impl From<Vec<u8>> for RequestBody {
    fn from(bytes: Vec<u8>) -> Self {
        Self(BodyKind::Bytes(bytes.into()))
    }
}
impl From<String> for RequestBody {
    fn from(text: String) -> Self {
        Self(BodyKind::Bytes(text.into()))
    }
}
impl From<&'static str> for RequestBody {
    fn from(text: &'static str) -> Self {
        Self(BodyKind::Bytes(Bytes::from_static(text.as_bytes())))
    }
}

pub mod origin {
    use std::{
        cell::RefCell,
        future::Future,
        pin::Pin,
        sync::Arc,
        task::{Context, Poll},
    };

    #[derive(Clone, Debug, Default, Eq, PartialEq)]
    pub struct Origin {
        pub context: Option<Arc<str>>,
        pub session: Option<Arc<str>>,
    }

    impl Origin {
        pub fn scope<F: Future>(self, future: F) -> Scoped<F> {
            Scoped {
                origin: self,
                future: Box::pin(future),
            }
        }
    }

    thread_local! {
        static CURRENT: RefCell<Origin> = const { RefCell::new(Origin { context: None, session: None }) };
    }

    #[must_use]
    pub fn current() -> Option<Arc<str>> {
        CURRENT.with_borrow(|o| o.context.clone())
    }

    #[must_use]
    pub fn session() -> Option<Arc<str>> {
        CURRENT.with_borrow(|o| o.session.clone())
    }

    #[must_use]
    pub fn captured() -> Origin {
        CURRENT.with_borrow(Clone::clone)
    }

    pub fn scope<F: Future>(origin: Option<Arc<str>>, future: F) -> Scoped<F> {
        Origin {
            context: origin,
            session: None,
        }
        .scope(future)
    }

    pub struct Scoped<F> {
        origin: Origin,
        future: Pin<Box<F>>,
    }

    struct Entered<'a>(&'a mut Origin, Origin);

    impl Drop for Entered<'_> {
        fn drop(&mut self) {
            *self.0 = CURRENT.replace(std::mem::take(&mut self.1));
        }
    }

    impl<F: Future> Future for Scoped<F> {
        type Output = F::Output;

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
            let this = self.get_mut();
            let previous = CURRENT.replace(std::mem::take(&mut this.origin));
            let _entered = Entered(&mut this.origin, previous);
            this.future.as_mut().poll(cx)
        }
    }
}

pub mod retry {
    use std::time::Duration;

    use crate::types::{HeaderMap, HeaderName};

    const SHOULD_RETRY: HeaderName = HeaderName::from_static("x-should-retry");
    const RETRY_AFTER_MS: HeaderName = HeaderName::from_static("retry-after-ms");
    pub const PATIENCE: Duration = Duration::from_secs(600);

    #[must_use]
    pub fn should_retry(headers: &HeaderMap) -> Option<bool> {
        match headers.get(SHOULD_RETRY)?.as_bytes() {
            b"true" => Some(true),
            b"false" => Some(false),
            _ => None,
        }
    }

    #[must_use]
    pub fn patient_delay(delay: Duration, waited: Duration, retries_left: u32) -> Duration {
        let share =
            PATIENCE.saturating_sub(waited) / 2_u32.checked_pow(retries_left).unwrap_or(u32::MAX);
        delay.max(share)
    }

    #[must_use]
    pub const fn retryable_status(status: u16) -> bool {
        matches!(status, 408 | 409 | 429 | 500..=599)
    }

    #[must_use]
    pub const fn patient_status(status: u16) -> bool {
        matches!(status, 429 | 502 | 503 | 504 | 529)
    }

    #[must_use]
    pub fn is_transient_auth_401(body: &str) -> bool {
        let lower = body.to_ascii_lowercase();
        [
            "status=429",
            "status=502",
            "status=503",
            "status=504",
            "status=529",
            "http 502",
            "http 503",
            "http 504",
            "error 502",
            "error 503",
            "error 504",
            r#""status":503"#,
            r#""status": 503"#,
            r#""code":503"#,
            r#""code": 503"#,
            "too many concurrent requests",
            "service unavailable",
            "temporarily unavailable",
            "overloaded",
            "rate limit",
            "bad gateway",
            "gateway timeout",
            "upstream connect error",
            "upstream request timeout",
        ]
        .into_iter()
        .any(|needle| lower.contains(needle))
    }

    #[must_use]
    pub fn is_cloudflare_waf_html(body: &str) -> bool {
        let lower = body.to_ascii_lowercase();
        (lower.contains("<!doctype html") || lower.contains("<html"))
            && [
                "cf-ray",
                "cf_chl",
                "cloudflare",
                "cdn-cgi",
                "just a moment",
                "attention required",
                "challenge-platform",
                "checking your browser",
                "sorry, you have been blocked",
            ]
            .into_iter()
            .any(|marker| lower.contains(marker))
    }

    fn transient_body(status: u16, body: &str) -> bool {
        (status == 401 && is_transient_auth_401(body))
            || (status == 403 && is_cloudflare_waf_html(body))
    }

    #[must_use]
    pub fn retryable_status_with_body(status: u16, body: &str) -> bool {
        retryable_status(status) || transient_body(status, body)
    }

    #[must_use]
    pub fn patient_status_with_body(status: u16, body: &str) -> bool {
        patient_status(status) || transient_body(status, body)
    }

    #[must_use]
    pub fn jittered_backoff(base_ms: u64, attempt: u32, cap_ms: u64) -> Duration {
        let raw = base_ms.saturating_mul(1u64 << attempt.min(10)).min(cap_ms);
        let mut entropy = [0u8; 2];
        let percent = if nanocode_platform::fill_random(&mut entropy).is_ok() {
            75 + u64::from(u16::from_le_bytes(entropy) % 51)
        } else {
            100 + u64::from(attempt.wrapping_mul(17) % 26)
        };
        Duration::from_millis(raw.saturating_mul(percent) / 100)
    }

    #[must_use]
    pub fn retry_after(headers: &HeaderMap) -> Option<Duration> {
        retry_after_ms(headers).or_else(|| {
            headers
                .get(crate::types::header::RETRY_AFTER)?
                .to_str()
                .ok()?
                .trim()
                .parse()
                .ok()
                .map(Duration::from_secs)
        })
    }

    #[must_use]
    pub fn retry_after_ms(headers: &HeaderMap) -> Option<Duration> {
        let ms: f64 = headers
            .get(RETRY_AFTER_MS)?
            .to_str()
            .ok()?
            .trim()
            .parse()
            .ok()?;
        Duration::try_from_secs_f64(ms / 1000.0).ok()
    }
}
