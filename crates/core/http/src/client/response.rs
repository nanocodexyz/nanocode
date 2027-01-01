use std::{collections::VecDeque, fmt, pin::Pin, sync::Arc, time::Duration};

use crate::{
    types::{HeaderMap, StatusCode, Version, header::CONTENT_LENGTH},
    wire::{BodyReader, WireError},
};
use nanocode_bytes::Bytes;
use nanocode_platform::{Instant, now};
use nanocode_sync::{FutureExt, Stream, StreamExt, stream::BoxStream};
use nanocode_url::Url;
use serde::de::DeserializeOwned;

use super::{Error, Key, Pool, Result, TimedOut, timeout_at};

pub type ResponseStream = Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>;

pub(crate) struct Incoming {
    pub(crate) reader: BodyReader,
    pub(crate) reuse: Option<(Arc<Pool>, Key)>,
    pub(crate) deadline: Option<Instant>,
    pub(crate) read_timeout: Option<Duration>,
    pub(crate) buffered: VecDeque<Bytes>,
    pub(crate) failed: Option<WireError>,
}

impl Incoming {
    fn settle(&mut self) {
        while self.failed.is_none() && !self.reader.is_done() && self.reader.has_unread() {
            match self.reader.next().now_or_never() {
                Some(Ok(Some(chunk))) => self.buffered.push_back(chunk),
                Some(Ok(None)) | None => return,
                Some(Err(e)) => self.failed = Some(e),
            }
        }
    }

    async fn next(&mut self) -> Result<Option<Bytes>> {
        if let Some(chunk) = self.buffered.pop_front() {
            return Ok(Some(chunk));
        }
        if let Some(err) = self.failed.take() {
            return Err(Error::body(err));
        }
        let read = self.read_timeout.map(|t| now() + t);
        let deadline = match (self.deadline, read) {
            (Some(d), Some(r)) => Some(d.min(r)),
            (d, r) => d.or(r),
        };
        let fut = self.reader.next();
        let chunk = match deadline {
            Some(d) => timeout_at(d, fut)
                .await
                .map_err(|_| Error::body(TimedOut))?,
            None => fut.await,
        }
        .map_err(Error::body)?;
        Ok(chunk)
    }

    fn finish(self) {
        assert!(self.reader.is_done());
        if let Some((pool, key)) = self.reuse {
            pool.checkin(key, self.reader.into_connection());
        }
    }

    fn release(mut self) {
        if self.reuse.is_none() {
            return;
        }
        self.settle();
        if !self.reader.is_done()
            && self.failed.is_none()
            && let Some(Ok(Some(chunk))) = self.reader.next().now_or_never()
        {
            self.buffered.push_back(chunk);
            self.settle();
        }
        if self.reader.is_done() && self.failed.is_none() {
            self.finish();
        }
    }
}

enum Body {
    Incoming(Box<Incoming>),
    Buffered(VecDeque<Bytes>),
    Stream(ResponseStream),
    Done,
}

pub struct Response {
    status: StatusCode,
    version: Version,
    headers: HeaderMap,
    url: Url,
    body: Body,
}

impl Response {
    pub(crate) fn incoming(
        status: StatusCode,
        version: Version,
        headers: HeaderMap,
        url: Url,
        mut incoming: Incoming,
    ) -> Self {
        if incoming.reuse.is_some() {
            incoming.settle();
        }
        let body = if incoming.reader.is_done() && incoming.buffered.is_empty() {
            incoming.finish();
            Body::Done
        } else if incoming.reader.is_done() && incoming.failed.is_none() {
            let buffered = std::mem::take(&mut incoming.buffered);
            incoming.finish();
            Body::Buffered(buffered)
        } else {
            Body::Incoming(Box::new(incoming))
        };
        Self {
            status,
            version,
            headers,
            url,
            body,
        }
    }

    pub fn from_stream<S>(status: StatusCode, headers: HeaderMap, url: Url, body: S) -> Self
    where
        S: Stream<Item = Result<Bytes>> + Send + 'static,
    {
        Self {
            status,
            version: Version::HTTP_11,
            headers,
            url,
            body: Body::Stream(Box::pin(body)),
        }
    }

    #[must_use]
    pub const fn status(&self) -> StatusCode {
        self.status
    }

    pub const fn status_mut(&mut self) -> &mut StatusCode {
        &mut self.status
    }

    #[must_use]
    pub const fn version(&self) -> Version {
        self.version
    }

    #[must_use]
    pub const fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    pub const fn headers_mut(&mut self) -> &mut HeaderMap {
        &mut self.headers
    }

    #[must_use]
    pub const fn url(&self) -> &Url {
        &self.url
    }

    #[must_use]
    pub fn content_length(&self) -> Option<u64> {
        match &self.body {
            Body::Done => Some(0),
            Body::Stream(_) => None,
            Body::Incoming(_) | Body::Buffered(_) => self
                .headers
                .get(CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse().ok()),
        }
    }

    pub async fn chunk(&mut self) -> Result<Option<Bytes>> {
        loop {
            let chunk = match &mut self.body {
                Body::Done => return Ok(None),
                Body::Incoming(inc) => inc.next().await,
                Body::Buffered(buf) => Ok(buf.pop_front()),
                Body::Stream(stream) => stream.next().await.transpose(),
            };
            match chunk {
                Ok(Some(c)) if c.is_empty() => {}
                Ok(Some(c)) => return Ok(Some(c)),
                Ok(None) => {
                    if let Body::Incoming(inc) = std::mem::replace(&mut self.body, Body::Done) {
                        inc.finish();
                    }
                    return Ok(None);
                }
                Err(e) => {
                    self.body = Body::Done;
                    return Err(e);
                }
            }
        }
    }

    pub async fn bytes(mut self) -> Result<Bytes> {
        let Some(first) = self.chunk().await? else {
            return Ok(Bytes::new());
        };
        let Some(second) = self.chunk().await? else {
            return Ok(first);
        };
        let mut bytes = Vec::with_capacity(first.len() + second.len());
        bytes.extend_from_slice(&first);
        bytes.extend_from_slice(&second);
        while let Some(chunk) = self.chunk().await? {
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes.into())
    }

    pub async fn text(self) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.bytes().await?).into_owned())
    }

    pub async fn json<T: DeserializeOwned>(self) -> Result<T> {
        serde_json::from_slice(&self.bytes().await?).map_err(Error::decode)
    }

    #[must_use]
    pub fn bytes_stream(self) -> BoxStream<'static, Result<Bytes>> {
        nanocode_sync::stream::unfold(self, |mut resp| async move {
            resp.chunk().await.transpose().map(|c| (c, resp))
        })
        .boxed()
    }

    pub fn error_for_status(self) -> Result<Self> {
        self.error_for_status_ref()?;
        Ok(self)
    }

    pub fn error_for_status_ref(&self) -> Result<&Self> {
        if self.status.is_client_error() || self.status.is_server_error() {
            Err(Error::for_status(self.status, self.url.clone()))
        } else {
            Ok(self)
        }
    }

    #[must_use]
    pub fn map_body(
        self,
        body: impl FnOnce(BoxStream<'static, Result<Bytes>>) -> ResponseStream,
    ) -> Self {
        Self {
            status: self.status,
            version: self.version,
            headers: self.headers.clone(),
            url: self.url.clone(),
            body: Body::Stream(body(self.bytes_stream())),
        }
    }
}

impl Drop for Response {
    fn drop(&mut self) {
        if let Body::Incoming(inc) = std::mem::replace(&mut self.body, Body::Done) {
            inc.release();
        }
    }
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Response")
            .field("url", &self.url.as_str())
            .field("status", &self.status)
            .field("headers", &self.headers)
            .finish()
    }
}
