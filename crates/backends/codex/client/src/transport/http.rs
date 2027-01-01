use std::{sync::Arc, time::Duration};

use nanocode_http::types::header;
#[cfg(not(target_family = "wasm"))]
use nanocode_http::{
    layer::{self, retry},
    types::{HeaderMap, HeaderValue},
};

use super::{
    OutgoingRequest, RetryReceipt,
    host::{HostConnectRequest, HostError, HostHttpBody, HostTransport},
    idle::{IdleTimer, STREAM_IDLE_TIMEOUT},
};
#[cfg(not(target_family = "wasm"))]
use super::{
    RetryAfter,
    wire::{CommonHeaders, TURN_STATE_HEADER, header_str, write_common_headers},
};
#[cfg(not(target_family = "wasm"))]
use crate::client::OpenAiAuthMode;
use crate::client::{OpenAiAuthSnapshot, ResponsesError, monotonic_now_ns, socket::ReceivedText};

pub(super) fn wrap_received(text: String) -> ReceivedText {
    ReceivedText {
        #[cfg(not(target_family = "wasm"))]
        text: text.into(),
        #[cfg(target_family = "wasm")]
        text,
        received_ns: monotonic_now_ns(),
        retry_receipt: RetryReceipt::now(),
    }
}

fn stream_stalled() -> ResponsesError {
    ResponsesError::HttpRequest {
        detail: format!(
            "the Responses stream sent no data for {} s; {}",
            STREAM_IDLE_TIMEOUT.as_secs(),
            super::idle::STALLED
        ),
        retryable: true,
        timeout: true,
    }
}

pub(super) enum StreamBody {
    #[cfg(not(target_family = "wasm"))]
    Reqwest(nanocode_http::Response),
    #[cfg(not(target_family = "wasm"))]
    Layered(layer::Body),
    Host(Box<dyn HostHttpBody>),
}

impl StreamBody {
    pub(super) async fn push_next(
        &mut self,
        decoder: &mut SseDecoder,
        idle: &mut IdleTimer,
        timeout: Duration,
        on_timeout: impl FnOnce() -> ResponsesError,
    ) -> Result<bool, ResponsesError> {
        let pushed = match self {
            #[cfg(not(target_family = "wasm"))]
            Self::Reqwest(r) => idle
                .within(timeout, r.chunk())
                .await
                .ok_or_else(on_timeout)?
                .map_err(map_http_error)?
                .map(|c| decoder.push(&c)),
            #[cfg(not(target_family = "wasm"))]
            Self::Layered(b) => {
                use nanocode_sync::StreamExt;
                idle.within(timeout, b.next())
                    .await
                    .ok_or_else(on_timeout)?
                    .transpose()
                    .map_err(map_layer_error)?
                    .map(|c| decoder.push(&c))
            }
            Self::Host(b) => idle
                .within(timeout, b.next())
                .await
                .ok_or_else(on_timeout)?
                .map_err(map_host_error)?
                .map(|c| decoder.push(&c)),
        };
        Ok(pushed.is_some())
    }
}

#[cfg(not(target_family = "wasm"))]
pub(super) async fn execute_native(
    client: &nanocode_http::Client,
    layer: Option<&dyn layer::Layer>,
    request: nanocode_http::Request,
    trace_rejection: bool,
    on_rejected: impl FnOnce(u16, String, Option<RetryAfter>, Option<bool>) -> ResponsesError,
) -> Result<(StreamBody, HeaderMap, Option<Box<dyn layer::EventHook>>), ResponsesError> {
    if let Some(layer) = layer {
        use nanocode_sync::StreamExt;
        let req = layer::Request {
            method: request.method().clone(),
            url: request.url().to_string(),
            headers: request.headers().clone(),
            body: request
                .body()
                .and_then(nanocode_http::Body::request_body)
                .unwrap_or_default(),
        };
        let sender = nanocode_http::ClientSender::new(client);
        let (status, headers, mut body, events) = layer
            .send(req, layer::Next::new(&sender))
            .await
            .map_err(map_layer_error)?
            .into_parts();
        if !status.is_success() {
            let mut bytes = Vec::new();
            while let Some(chunk) = body.next().await {
                match chunk {
                    Ok(c) => bytes.extend(c),
                    Err(_) => {
                        bytes.clear();
                        break;
                    }
                }
            }
            return Err(on_rejected(
                status.as_u16(),
                String::from_utf8_lossy(&bytes).into_owned(),
                RetryAfter::from_headers(&headers),
                retry::should_retry(&headers),
            ));
        }
        return Ok((StreamBody::Layered(body), headers, events));
    }
    let resp = client
        .execute(request)
        .await
        .map(nanocode_http::decode_flate_response)
        .map_err(map_http_error)?;
    let status = resp.status();
    if !status.is_success() {
        let retry_after = RetryAfter::from_headers(resp.headers());
        let should_retry = retry::should_retry(resp.headers());
        if trace_rejection {
            nanocode_trace::debug!(
                target: "nanocode::responses::http",
                status = status.as_u16(),
                retry_after_deadline_ms = retry_after.map(RetryAfter::deadline_unix_ms),
                "Responses HTTPS rejection advice captured before body"
            );
        }
        let body = resp.text().await.unwrap_or_default();
        return Err(on_rejected(
            status.as_u16(),
            body,
            retry_after,
            should_retry,
        ));
    }
    let headers = resp.headers().clone();
    Ok((StreamBody::Reqwest(resp), headers, None))
}

#[derive(Clone)]
pub(crate) struct ResponsesHttp {
    #[cfg(not(target_family = "wasm"))]
    client: nanocode_http::Client,
    #[cfg(not(target_family = "wasm"))]
    chat_client: Option<nanocode_http::Client>,
    chat_gateway: Option<Arc<super::chat::ChatGateway>>,
    #[cfg(not(target_family = "wasm"))]
    layer: Option<Arc<dyn layer::Layer>>,
    host: Option<Arc<dyn HostTransport>>,
    gateway: Option<Arc<super::ResponsesGateway>>,
    prompt_cache_retention: Option<crate::client::PromptCacheRetention>,
}

pub(crate) enum ResponsesHttpStream {
    Anthropic(Box<super::anthropic::AnthropicStream>),
    Chat(Box<super::chat::ChatStream>),
    Sse(SseStream),
}

pub(crate) struct SseStream {
    body: Option<StreamBody>,
    #[cfg(not(target_family = "wasm"))]
    hook: Option<(
        Box<dyn layer::EventHook>,
        Option<layer::BoxFuture<'static, Result<(), layer::Error>>>,
    )>,
    decoder: SseDecoder,
    idle: IdleTimer,
}

pub(crate) struct HttpMetadata {
    pub(crate) reasoning_included: bool,
    pub(crate) turn_state: Option<String>,
}

impl HttpMetadata {
    pub(super) const EMPTY: Self = Self {
        reasoning_included: false,
        turn_state: None,
    };
}

impl ResponsesHttp {
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn new(
        client: nanocode_http::Client,
        host: Option<Arc<dyn HostTransport>>,
        chat_gateway: Option<Arc<super::chat::ChatGateway>>,
        gateway: Option<Arc<super::ResponsesGateway>>,
        layer: Option<Arc<dyn layer::Layer>>,
        prompt_cache_retention: Option<crate::client::PromptCacheRetention>,
    ) -> Self {
        Self {
            client,
            chat_client: chat_gateway
                .as_ref()
                .map(|_| super::chat::ChatGateway::http_client()),
            chat_gateway,
            layer,
            host,
            gateway,
            prompt_cache_retention,
        }
    }

    #[cfg(target_family = "wasm")]
    pub(crate) fn new(
        host: Option<Arc<dyn HostTransport>>,
        chat_gateway: Option<Arc<super::chat::ChatGateway>>,
        gateway: Option<Arc<super::ResponsesGateway>>,
        prompt_cache_retention: Option<crate::client::PromptCacheRetention>,
    ) -> Self {
        Self {
            chat_gateway,
            host,
            gateway,
            prompt_cache_retention,
        }
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) async fn preconnect(&self, api_base_url: &str) -> Result<(), ResponsesError> {
        if self.host.is_some() || self.chat_gateway.is_some() || self.layer.is_some() {
            return Ok(());
        }
        self.client
            .preconnect(super::endpoint::responses_url(api_base_url))
            .await
            .map_err(map_http_error)
    }

    #[cfg(target_family = "wasm")]
    #[expect(
        clippy::unused_async,
        reason = "a WebAssembly host opens its own connections"
    )]
    pub(crate) async fn preconnect(&self, _api_base_url: &str) -> Result<(), ResponsesError> {
        Ok(())
    }

    pub(crate) async fn send(
        &self,
        api_base_url: &str,
        auth: &OpenAiAuthSnapshot,
        session_id: &str,
        thread_id: &str,
        turn_state: Option<&str>,
        request: &OutgoingRequest,
    ) -> Result<(ResponsesHttpStream, HttpMetadata), ResponsesError> {
        if let Some(gw) = &self.chat_gateway {
            let text = request.text()?;
            if let Some(host) = self.host.as_deref() {
                return gw
                    .send_host(host, api_base_url, auth, session_id, thread_id, &text)
                    .await;
            }
            #[cfg(not(target_family = "wasm"))]
            if let Some(client) = &self.chat_client {
                return gw.send(client, api_base_url, auth, &text).await;
            }
            return Err(ResponsesError::HostUnavailable);
        }
        if super::anthropic::is_anthropic_request(request) {
            let ret = (!crate::sim::mutated(crate::sim::Mutation::PromptCacheRetentionDropped))
                .then_some(self.prompt_cache_retention)
                .flatten();
            if let Some(host) = self.host.as_deref() {
                return super::anthropic::send_host(
                    host,
                    api_base_url,
                    auth,
                    session_id,
                    thread_id,
                    request,
                    ret,
                )
                .await;
            }
            #[cfg(not(target_family = "wasm"))]
            return super::anthropic::send(
                &self.client,
                self.layer.as_deref(),
                api_base_url,
                auth,
                session_id,
                request,
                ret,
            )
            .await;
            #[cfg(target_family = "wasm")]
            return Err(ResponsesError::HostUnavailable);
        }
        if self.host.is_some() || cfg!(target_family = "wasm") {
            return self
                .send_host(
                    api_base_url,
                    auth,
                    session_id,
                    thread_id,
                    turn_state,
                    request,
                )
                .await;
        }
        #[cfg(not(target_family = "wasm"))]
        {
            self.send_native(
                api_base_url,
                auth,
                session_id,
                thread_id,
                turn_state,
                request,
            )
            .await
        }
        #[cfg(target_family = "wasm")]
        {
            Err(ResponsesError::HostUnavailable)
        }
    }

    #[cfg(not(target_family = "wasm"))]
    async fn send_native(
        &self,
        api_base_url: &str,
        auth: &OpenAiAuthSnapshot,
        session_id: &str,
        thread_id: &str,
        turn_state: Option<&str>,
        request: &OutgoingRequest,
    ) -> Result<(ResponsesHttpStream, HttpMetadata), ResponsesError> {
        let mut headers = HeaderMap::new();
        let cfg = CommonHeaders {
            bearer: auth.sends_bearer().then(|| auth.bearer()),
            account_id: auth.account_id(),
            fedramp: auth.is_fedramp(),
            session_id,
            thread_id,
            turn_state,
            responses_lite: request.responses_lite(),
        };
        write_common_headers(&mut headers, &cfg).map_err(|(_, e)| ResponsesError::HttpRequest {
            retryable: false,
            timeout: false,
            detail: e.to_string(),
        })?;
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        headers.insert(
            header::ACCEPT,
            HeaderValue::from_static("text/event-stream"),
        );
        let mut builder = self
            .client
            .post(super::endpoint::responses_url(api_base_url))
            .headers(headers);
        if let Some(s) = self
            .gateway
            .as_deref()
            .and_then(|g| g.session_header(session_id))
        {
            builder = builder.header(s.name(), s.value());
        }
        for h in self
            .gateway
            .as_deref()
            .map_or(&[][..], super::ResponsesGateway::headers)
        {
            builder = builder.header(h.name(), h.value());
        }
        builder = if auth.mode() == OpenAiAuthMode::ChatGpt && self.gateway.is_none() {
            let body = request.text()?.into_owned();
            let err = |e: &dyn std::error::Error| ResponsesError::HttpRequest {
                retryable: false,
                timeout: false,
                detail: format!("zstd request body: {e}"),
            };
            let encoded = nanocode_platform::spawn_blocking(move || {
                nanocode_zstd::compress(body.as_bytes(), 3)
            })
            .await
            .map_err(|e| err(&e))?
            .map_err(|e| err(&e))?;
            nanocode_trace::Span::current().record("request.zstd_bytes", encoded.len());
            builder
                .header(header::CONTENT_ENCODING, "zstd")
                .body(encoded)
        } else {
            builder.body(request.request_body())
        };
        let req = builder.build().map_err(map_http_error)?;
        let (body, resp_headers, events) = execute_native(
            &self.client,
            self.layer.as_deref(),
            req,
            true,
            ResponsesError::http_rejected,
        )
        .await?;
        let meta = HttpMetadata {
            reasoning_included: resp_headers.contains_key("x-reasoning-included"),
            turn_state: header_str(&resp_headers, TURN_STATE_HEADER),
        };
        let stream = SseStream {
            body: Some(body),
            decoder: SseDecoder {
                track_events: events.is_some(),
                ..SseDecoder::default()
            },
            hook: events.map(|e| (e, None)),
            idle: IdleTimer::default(),
        };
        Ok((ResponsesHttpStream::Sse(stream), meta))
    }

    async fn send_host(
        &self,
        api_base_url: &str,
        auth: &OpenAiAuthSnapshot,
        session_id: &str,
        thread_id: &str,
        turn_state: Option<&str>,
        request: &OutgoingRequest,
    ) -> Result<(ResponsesHttpStream, HttpMetadata), ResponsesError> {
        let host = self
            .host
            .as_deref()
            .ok_or(ResponsesError::HostUnavailable)?;
        let endpoint = super::endpoint::responses_url(api_base_url);
        let turn_state =
            turn_state.filter(|v| header::HeaderValue::from_bytes(v.as_bytes()).is_ok());
        let headers: Vec<_> = self.gateway.as_deref().map_or_else(Vec::new, |g| {
            g.headers()
                .iter()
                .cloned()
                .chain(g.session_header(session_id))
                .collect()
        });
        let mut connect = HostConnectRequest::new_with_thread_id(
            &endpoint,
            auth.bearer(),
            auth.account_id(),
            auth.is_fedramp(),
            session_id,
            thread_id,
            turn_state,
        )
        .with_headers(&headers);
        if !request.responses_lite() {
            connect = connect.without_responses_lite();
        }
        let resp = host
            .http_body(connect, request.request_body())
            .await
            .map_err(map_host_error)?;
        let meta = HttpMetadata {
            reasoning_included: resp.metadata.reasoning_included(),
            turn_state: resp.metadata.turn_state().map(str::to_owned),
        };
        let stream = SseStream {
            body: Some(StreamBody::Host(resp.body)),
            #[cfg(not(target_family = "wasm"))]
            hook: None,
            decoder: SseDecoder::default(),
            idle: IdleTimer::default(),
        };
        Ok((ResponsesHttpStream::Sse(stream), meta))
    }
}

impl ResponsesHttpStream {
    pub(crate) fn anthropic(stream: super::anthropic::AnthropicStream) -> Self {
        Self::Anthropic(Box::new(stream))
    }
    pub(crate) fn chat(stream: super::chat::ChatStream) -> Self {
        Self::Chat(Box::new(stream))
    }
    pub(crate) async fn next_text(&mut self) -> Result<ReceivedText, ResponsesError> {
        match self {
            Self::Anthropic(s) => s.next_text().await,
            Self::Chat(s) => s.next_text().await,
            Self::Sse(s) => s.next_text().await,
        }
    }
    pub(crate) fn try_next_text(&mut self) -> Result<Option<ReceivedText>, ResponsesError> {
        match self {
            Self::Anthropic(s) => Ok(s.try_next_text()),
            Self::Chat(s) => Ok(s.try_next_text()),
            Self::Sse(s) => s.buffered_text(),
        }
    }
}

impl SseStream {
    async fn next_text(&mut self) -> Result<ReceivedText, ResponsesError> {
        loop {
            #[cfg(not(target_family = "wasm"))]
            if let Some(pending) = self.hook.as_mut().and_then(|(_, p)| p.take()) {
                self.idle
                    .within(STREAM_IDLE_TIMEOUT, pending)
                    .await
                    .ok_or_else(stream_stalled)?
                    .map_err(map_layer_error)?;
            }
            if let Some(text) = self.buffered_text()? {
                return Ok(text);
            }
            #[cfg(not(target_family = "wasm"))]
            if self.hook.as_ref().is_some_and(|(_, p)| p.is_some()) {
                continue;
            }
            let Some(body) = self.body.as_mut() else {
                return Err(ResponsesError::UnexpectedEnd);
            };
            if !body
                .push_next(
                    &mut self.decoder,
                    &mut self.idle,
                    STREAM_IDLE_TIMEOUT,
                    stream_stalled,
                )
                .await?
            {
                self.body = None;
                self.decoder.finish();
            }
        }
    }

    fn buffered_text(&mut self) -> Result<Option<ReceivedText>, ResponsesError> {
        let Some(text) = self.decoder.next()? else {
            return Ok(None);
        };
        #[cfg(not(target_family = "wasm"))]
        if let Some((events, pending)) = self.hook.as_mut()
            && let Some(fut) = events.event(layer::Event {
                name: self.decoder.dispatched_event.as_deref(),
                data: &text,
            })
        {
            *pending = Some(fut);
            return Ok(None);
        }
        let (received_ns, retry_receipt) = self
            .decoder
            .received
            .unwrap_or_else(|| (monotonic_now_ns(), RetryReceipt::now()));
        Ok(Some(ReceivedText {
            #[cfg(not(target_family = "wasm"))]
            text: text.into(),
            #[cfg(target_family = "wasm")]
            text,
            received_ns,
            retry_receipt,
        }))
    }
}

#[derive(Default)]
pub(crate) struct SseDecoder {
    bytes: Vec<u8>,
    cursor: usize,
    scan_start: usize,
    data: Vec<String>,
    finished: bool,
    received: Option<(u64, RetryReceipt)>,
    track_events: bool,
    event: Option<String>,
    dispatched_event: Option<String>,
}

impl SseDecoder {
    pub(crate) fn push(&mut self, chunk: &[u8]) {
        self.received = Some((monotonic_now_ns(), RetryReceipt::now()));
        self.compact();
        self.bytes.extend_from_slice(chunk);
    }

    pub(crate) fn finish(&mut self) {
        self.finished = true;
        self.compact();
        if !self.bytes.is_empty() {
            self.bytes.push(b'\n');
        }
        self.bytes.push(b'\n');
    }

    pub(crate) fn next(&mut self) -> Result<Option<String>, ResponsesError> {
        loop {
            let Some(rel) = memchr::memchr(b'\n', &self.bytes[self.scan_start..]) else {
                self.scan_start = self.bytes.len();
                return Ok(None);
            };
            let (start, nl) = (self.cursor, self.scan_start + rel);
            self.cursor = nl + 1;
            self.scan_start = self.cursor;
            let end = nl - usize::from(nl > start && self.bytes[nl - 1] == b'\r');
            let line = std::str::from_utf8(&self.bytes[start..end]).map_err(|e| {
                ResponsesError::InvalidSseUtf8 {
                    detail: e.to_string(),
                }
            })?;
            if line.is_empty() {
                let name = self.event.take();
                if self.data.is_empty() {
                    if self.finished && self.cursor == self.bytes.len() {
                        return Ok(None);
                    }
                    continue;
                }
                let event = if self.data.len() == 1 {
                    self.data.pop().expect("one SSE data line exists")
                } else {
                    let s = self.data.join("\n");
                    self.data.clear();
                    s
                };
                if event == "[DONE]" {
                    continue;
                }
                self.dispatched_event = name;
                return Ok(Some(event));
            }
            if let Some(d) = line.strip_prefix("data:") {
                self.data.push(d.strip_prefix(' ').unwrap_or(d).to_owned());
            } else if self.track_events
                && let Some(n) = line.strip_prefix("event:")
            {
                self.event = Some(n.strip_prefix(' ').unwrap_or(n).to_owned());
            }
        }
    }

    fn compact(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let rem = self.bytes.len() - self.cursor;
        self.bytes.copy_within(self.cursor.., 0);
        self.bytes.truncate(rem);
        self.scan_start -= self.cursor;
        self.cursor = 0;
    }
}

#[cfg(not(target_family = "wasm"))]
pub(super) fn map_layer_error(e: layer::Error) -> ResponsesError {
    if e.is_interrupted() {
        return ResponsesError::Interrupted {
            detail: e.detail().to_owned(),
        };
    }
    ResponsesError::HttpRequest {
        retryable: e.is_retryable(),
        timeout: e.is_timeout(),
        detail: e.detail().to_owned(),
    }
}

#[cfg(not(target_family = "wasm"))]
pub(super) fn map_http_error(e: nanocode_http::Error) -> ResponsesError {
    ResponsesError::HttpRequest {
        retryable: nanocode_http::retryable(&e),
        timeout: e.is_timeout(),
        detail: nanocode_http::error_detail(&e),
    }
}

pub(crate) fn map_host_error(error: HostError) -> ResponsesError {
    match error {
        HostError::HandshakeRejected {
            status,
            body,
            retry_after,
            should_retry,
        } => ResponsesError::http_rejected(status, body, retry_after, should_retry),
        HostError::Interrupted { detail } => ResponsesError::Interrupted { detail },
        HostError::Transport {
            detail,
            reconnectable,
        } => ResponsesError::HttpRequest {
            detail,
            retryable: reconnectable,
            timeout: false,
        },
    }
}
