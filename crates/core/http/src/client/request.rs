use std::{fmt, pin::Pin, sync::Arc, time::Duration};

use crate::{
    layer::{BodySource, RequestBody},
    types::{
        HeaderMap, HeaderName, HeaderValue, Method,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
};
use nanocode_bytes::Bytes;
use nanocode_sync::{Slot, Stream, TryStreamExt};
use nanocode_url::Url;
use serde::Serialize;

use super::{Client, Error, Pending, Result};

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;
pub type ChunkStream = Pin<Box<dyn Stream<Item = std::result::Result<Bytes, BoxError>> + Send>>;

pub struct Body(BodyKind);

enum BodyKind {
    Bytes(Bytes),
    Source(RequestBody),
    Stream(Slot<ChunkStream>, Option<u64>),
}

pub(crate) enum BodyParts {
    Bytes(Bytes),
    Source(RequestBody),
    Stream(ChunkStream, Option<u64>),
}

impl Body {
    #[must_use]
    pub const fn empty() -> Self {
        Self(BodyKind::Bytes(Bytes::new()))
    }

    pub fn source(source: impl BodySource) -> Self {
        Self(BodyKind::Source(RequestBody::source(source)))
    }

    #[must_use]
    pub fn request_body(&self) -> Option<RequestBody> {
        match &self.0 {
            BodyKind::Bytes(b) => Some(b.clone().into()),
            BodyKind::Source(b) => Some(b.clone()),
            BodyKind::Stream(..) => None,
        }
    }

    fn from_stream<S>(stream: S, length: Option<u64>) -> Self
    where
        S: nanocode_sync::TryStream + Send + 'static,
        S::Error: Into<BoxError>,
        Bytes: From<S::Ok>,
    {
        Self(BodyKind::Stream(
            Slot::new(Some(Box::pin(
                stream.map_ok(Bytes::from).map_err(Into::into),
            ))),
            length,
        ))
    }

    pub fn wrap_stream<S>(stream: S) -> Self
    where
        S: nanocode_sync::TryStream + Send + 'static,
        S::Error: Into<BoxError>,
        Bytes: From<S::Ok>,
    {
        Self::from_stream(stream, None)
    }

    pub fn sized_stream<S>(stream: S, length: u64) -> Self
    where
        S: nanocode_sync::TryStream + Send + 'static,
        S::Error: Into<BoxError>,
        Bytes: From<S::Ok>,
    {
        Self::from_stream(stream, Some(length))
    }

    #[must_use]
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match &self.0 {
            BodyKind::Bytes(b) => Some(b),
            _ => None,
        }
    }

    #[must_use]
    pub fn bytes(&self) -> Option<Bytes> {
        match &self.0 {
            BodyKind::Bytes(b) => Some(b.clone()),
            _ => None,
        }
    }

    #[must_use]
    pub fn try_clone(&self) -> Option<Self> {
        match &self.0 {
            BodyKind::Bytes(b) => Some(Self(BodyKind::Bytes(b.clone()))),
            BodyKind::Source(b) => Some(Self(BodyKind::Source(b.clone()))),
            BodyKind::Stream(..) => None,
        }
    }

    pub(crate) fn into_parts(self) -> BodyParts {
        match self.0 {
            BodyKind::Bytes(b) => BodyParts::Bytes(b),
            BodyKind::Source(b) => BodyParts::Source(b),
            BodyKind::Stream(s, l) => BodyParts::Stream(
                s.take()
                    .expect("a body stream is taken once, when the body is sent"),
                l,
            ),
        }
    }
}

impl Default for Body {
    fn default() -> Self {
        Self::empty()
    }
}

impl fmt::Debug for Body {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            BodyKind::Bytes(b) => f.debug_tuple("Body").field(&b.len()).finish(),
            BodyKind::Source(b) => f.debug_tuple("Body").field(b).finish(),
            BodyKind::Stream(..) => f.write_str("Body(stream)"),
        }
    }
}

impl From<RequestBody> for Body {
    fn from(body: RequestBody) -> Self {
        match body.as_bytes() {
            Some(b) => Self(BodyKind::Bytes(b.clone())),
            None => Self(BodyKind::Source(body)),
        }
    }
}

impl From<Arc<dyn BodySource>> for Body {
    fn from(source: Arc<dyn BodySource>) -> Self {
        Self(BodyKind::Source(RequestBody::shared(source)))
    }
}

macro_rules! body_from_bytes {
    ($($src:ty => |$v:ident| $expr:expr),+ $(,)?) => {
        $(impl From<$src> for Body {
            fn from($v: $src) -> Self {
                Self(BodyKind::Bytes($expr))
            }
        })+
    };
}

body_from_bytes!(
    Bytes => |b| b,
    Vec<u8> => |b| b.into(),
    String => |s| s.into(),
    &'static str => |s| Bytes::from_static(s.as_bytes()),
    &'static [u8] => |b| Bytes::from_static(b),
);

pub trait IntoUrl {
    fn into_url(self) -> Result<Url>;
}

impl IntoUrl for Url {
    fn into_url(self) -> Result<Url> {
        if self.has_host() {
            Ok(self)
        } else {
            Err(Error::builder(format!("URL {self} has no host")).with_url(self))
        }
    }
}

impl IntoUrl for &Url {
    fn into_url(self) -> Result<Url> {
        self.clone().into_url()
    }
}

impl IntoUrl for &str {
    fn into_url(self) -> Result<Url> {
        Url::parse(self).map_err(Error::builder)?.into_url()
    }
}

impl IntoUrl for String {
    fn into_url(self) -> Result<Url> {
        self.as_str().into_url()
    }
}

impl IntoUrl for &String {
    fn into_url(self) -> Result<Url> {
        self.as_str().into_url()
    }
}

pub struct Request {
    method: Method,
    url: Url,
    headers: HeaderMap,
    body: Option<Body>,
    timeout: Option<Duration>,
}

impl Request {
    #[must_use]
    pub fn new(method: Method, url: Url) -> Self {
        Self {
            method,
            url,
            headers: HeaderMap::new(),
            body: None,
            timeout: None,
        }
    }

    #[must_use]
    pub const fn method(&self) -> &Method {
        &self.method
    }

    pub const fn method_mut(&mut self) -> &mut Method {
        &mut self.method
    }

    #[must_use]
    pub const fn url(&self) -> &Url {
        &self.url
    }

    pub const fn url_mut(&mut self) -> &mut Url {
        &mut self.url
    }

    #[must_use]
    pub const fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    pub const fn headers_mut(&mut self) -> &mut HeaderMap {
        &mut self.headers
    }

    #[must_use]
    pub const fn body(&self) -> Option<&Body> {
        self.body.as_ref()
    }

    pub const fn body_mut(&mut self) -> &mut Option<Body> {
        &mut self.body
    }

    #[must_use]
    pub const fn timeout(&self) -> Option<&Duration> {
        self.timeout.as_ref()
    }

    pub const fn timeout_mut(&mut self) -> &mut Option<Duration> {
        &mut self.timeout
    }

    #[must_use]
    pub fn try_clone(&self) -> Option<Self> {
        let body = match &self.body {
            Some(b) => Some(b.try_clone()?),
            None => None,
        };
        Some(Self {
            method: self.method.clone(),
            url: self.url.clone(),
            headers: self.headers.clone(),
            body,
            timeout: self.timeout,
        })
    }

    pub(crate) fn into_parts(self) -> (Method, Url, HeaderMap, Option<Body>, Option<Duration>) {
        (self.method, self.url, self.headers, self.body, self.timeout)
    }
}

impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Request")
            .field("method", &self.method)
            .field("url", &self.url.as_str())
            .field("headers", &self.headers)
            .finish()
    }
}

#[must_use = "a RequestBuilder does nothing until it is sent"]
pub struct RequestBuilder {
    client: Client,
    request: Result<Request>,
}

impl RequestBuilder {
    pub(crate) const fn new(client: Client, request: Result<Request>) -> Self {
        Self { client, request }
    }

    pub const fn from_parts(client: Client, request: Request) -> Self {
        Self::new(client, Ok(request))
    }

    fn try_edit(mut self, edit: impl FnOnce(&mut Request) -> Result<()>) -> Self {
        if let Ok(req) = &mut self.request
            && let Err(e) = edit(req)
        {
            self.request = Err(e);
        }
        self
    }

    pub fn header<K, V>(self, key: K, value: V) -> Self
    where
        HeaderName: TryFrom<K>,
        <HeaderName as TryFrom<K>>::Error: Into<crate::types::Error>,
        HeaderValue: TryFrom<V>,
        <HeaderValue as TryFrom<V>>::Error: Into<crate::types::Error>,
    {
        self.header_sensitive(key, value, false)
    }

    fn header_sensitive<K, V>(self, key: K, value: V, sensitive: bool) -> Self
    where
        HeaderName: TryFrom<K>,
        <HeaderName as TryFrom<K>>::Error: Into<crate::types::Error>,
        HeaderValue: TryFrom<V>,
        <HeaderValue as TryFrom<V>>::Error: Into<crate::types::Error>,
    {
        self.try_edit(|req| {
            let key = HeaderName::try_from(key).map_err(|e| Error::builder(e.into()))?;
            let mut value = HeaderValue::try_from(value).map_err(|e| Error::builder(e.into()))?;
            value.set_sensitive(sensitive);
            req.headers_mut().append(key, value);
            Ok(())
        })
    }

    pub fn headers(mut self, headers: HeaderMap) -> Self {
        if let Ok(req) = &mut self.request {
            replace_headers(req.headers_mut(), headers);
        }
        self
    }

    pub fn bearer_auth<T: fmt::Display>(self, token: T) -> Self {
        self.header_sensitive(AUTHORIZATION, format!("Bearer {token}"), true)
    }

    pub fn body<T: Into<Body>>(mut self, body: T) -> Self {
        if let Ok(req) = &mut self.request {
            *req.body_mut() = Some(body.into());
        }
        self
    }

    pub const fn timeout(mut self, timeout: Duration) -> Self {
        if let Ok(req) = &mut self.request {
            *req.timeout_mut() = Some(timeout);
        }
        self
    }

    pub fn json<T: Serialize + ?Sized>(self, json: &T) -> Self {
        self.try_edit(|req| {
            let body = serde_json::to_vec(json).map_err(Error::builder)?;
            if !req.headers().contains_key(CONTENT_TYPE) {
                req.headers_mut()
                    .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            }
            *req.body_mut() = Some(body.into());
            Ok(())
        })
    }

    pub fn build(self) -> Result<Request> {
        self.request
    }

    #[must_use]
    pub fn build_split(self) -> (Client, Result<Request>) {
        (self.client, self.request)
    }

    pub fn send(self) -> Pending {
        match self.request {
            Ok(req) => self.client.execute(req),
            Err(e) => Box::pin(std::future::ready(Err(e))),
        }
    }

    #[must_use]
    pub fn try_clone(&self) -> Option<Self> {
        let req = self.request.as_ref().ok()?.try_clone()?;
        Some(Self {
            client: self.client.clone(),
            request: Ok(req),
        })
    }
}

impl fmt::Debug for RequestBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.request {
            Ok(req) => req.fmt(f),
            Err(e) => f.debug_tuple("RequestBuilder").field(e).finish(),
        }
    }
}

pub fn replace_headers(destination: &mut HeaderMap, source: HeaderMap) {
    destination.extend(source);
}
