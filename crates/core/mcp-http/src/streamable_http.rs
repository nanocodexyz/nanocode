use std::{collections::HashMap, future::Future, sync::Arc, time::Duration};

use nanocode_http::layer::{Body, Request, Sender};
use nanocode_http::types::{
    HeaderMap, HeaderName, HeaderValue, Method, StatusCode,
    header::{ACCEPT, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, WWW_AUTHENTICATE},
};
use nanocode_mcp::{
    Error as SessionError, Inbound, Message, Outgoing, RequestId, TransportError,
    protocol::{CANCELLED, INITIALIZE, INITIALIZED},
    sse,
};
use nanocode_platform::{sleep, timeout};
use nanocode_sync::{
    SingleFlight, Slot, StreamExt, Swap,
    future::{AbortHandle, Abortable},
};

#[cfg(not(target_family = "wasm"))]
use crate::oauth::OAuthRuntime;

pub(crate) const HEADER_SESSION_ID: HeaderName = HeaderName::from_static("mcp-session-id");
pub(crate) const HEADER_PROTOCOL_VERSION: HeaderName =
    HeaderName::from_static("mcp-protocol-version");
const HEADER_LAST_EVENT_ID: HeaderName = HeaderName::from_static("last-event-id");
pub(crate) const EVENT_STREAM_MIME_TYPE: &str = "text/event-stream";
pub(crate) const JSON_MIME_TYPE: &str = "application/json";
const ACCEPT_MCP: &str = "text/event-stream, application/json";
const RESERVED_HEADERS: [&str; 3] = ["accept", "mcp-session-id", "last-event-id"];
const MAX_SSE_EVENT_BYTES: usize = 16 * 1024 * 1024;
const SESSION_CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
const RESPONSE_DRAIN_TIMEOUT: Duration = Duration::from_millis(50);
const SSE_RETRY_BASE: Duration = Duration::from_secs(1);
const SESSION_EXPIRED: &str = "Session expired (HTTP 404)";
const CLOSED_BEFORE_RESPONSE: &str =
    "streamable HTTP response stream closed before its final response";

pub enum HttpAuth {
    None,
    Bearer(String),
    #[cfg(not(target_family = "wasm"))]
    OAuth(Arc<OAuthRuntime>),
    Source(Arc<dyn BearerSource>),
}

impl HttpAuth {
    async fn token(&self) -> Result<Option<String>, TransportError> {
        match self {
            Self::None => Ok(None),
            Self::Bearer(token) => Ok(Some(token.clone())),
            #[cfg(not(target_family = "wasm"))]
            Self::OAuth(runtime) => runtime
                .access_token()
                .await
                .map(Some)
                .map_err(TransportError::unsent),
            Self::Source(source) => source
                .token()
                .await
                .map(Some)
                .map_err(TransportError::unsent),
        }
    }

    async fn refresh(&self, sent: &str) -> Option<Result<String, String>> {
        match self {
            #[cfg(not(target_family = "wasm"))]
            Self::OAuth(runtime) => Some(runtime.refresh_after_rejection(sent).await),
            Self::Source(source) => Some(source.rejected(sent).await),
            Self::None | Self::Bearer(_) => None,
        }
    }

    async fn refused(&self, fresh: &str) {
        match self {
            Self::Source(source) => {
                if let Err(error) = source.rejected(fresh).await {
                    nanocode_trace::debug!(
                        "bearer source refused a rejected refreshed token: {error}"
                    );
                }
            }
            #[cfg(not(target_family = "wasm"))]
            Self::OAuth(runtime) => runtime.refused_after_refresh(fresh).await,
            Self::None | Self::Bearer(_) => {}
        }
    }
}

#[cfg(not(target_family = "wasm"))]
type BearerFuture<'a, T> = nanocode_sync::future::BoxFuture<'a, T>;
#[cfg(target_family = "wasm")]
type BearerFuture<'a, T> = nanocode_sync::future::LocalBoxFuture<'a, T>;

pub trait BearerSource: Send + Sync {
    fn token<'life0, 'async_trait>(
        &'life0 self,
    ) -> BearerFuture<'async_trait, Result<String, String>>
    where
        'life0: 'async_trait,
        Self: 'async_trait;

    fn rejected<'life0, 'life1, 'async_trait>(
        &'life0 self,
        token: &'life1 str,
    ) -> BearerFuture<'async_trait, Result<String, String>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait;
}

pub fn validate_custom_headers<'a>(
    names: impl IntoIterator<Item = &'a HeaderName>,
) -> Result<(), String> {
    for name in names {
        if RESERVED_HEADERS.contains(&name.as_str()) {
            return Err(format!(
                "Header name '{name}' is reserved and conflicts with default headers"
            ));
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub struct HttpOptions {
    pub max_response_bytes: Option<usize>,
    pub standalone_stream: bool,
    pub reuse_connections: bool,
}

impl Default for HttpOptions {
    fn default() -> Self {
        Self {
            max_response_bytes: None,
            standalone_stream: true,
            reuse_connections: false,
        }
    }
}

fn exceeded(limit: usize) -> TransportError {
    TransportError::new(format!(
        "MCP response exceeded its max_response_bytes of {limit} bytes; its outcome is unknown"
    ))
}

#[derive(Clone, Default)]
struct SessionState {
    id: Option<Arc<str>>,
    protocol_version: Option<HeaderValue>,
    initialize: Option<Message>,
}

pub(crate) enum Client {
    #[cfg(not(target_family = "wasm"))]
    Reqwest(nanocode_http::Client),
    Sender {
        sender: Arc<dyn Sender>,
        headers: HeaderMap,
    },
}

pub(crate) struct Reply {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    body: Body,
}

struct Shared {
    url: String,
    client: Client,
    auth: HttpAuth,
    inbound: Inbound,
    session: Swap<SessionState>,
    reinitialize: SingleFlight<Result<(), String>>,
    listener: Slot<Background>,
    options: HttpOptions,
}

enum PostError {
    SessionExpired,
    Failed(TransportError),
}

impl From<PostError> for TransportError {
    fn from(error: PostError) -> Self {
        match error {
            PostError::SessionExpired => Self::with_status(SESSION_EXPIRED, 404),
            PostError::Failed(error) => error,
        }
    }
}

enum StreamEnd {
    Response,
    Closed,
    Failed(String),
    Fatal(String),
}

#[derive(Default)]
struct Cursor {
    last_event_id: Option<String>,
    retry: Option<Duration>,
}

#[cfg(not(target_family = "wasm"))]
type Background = nanocode_executor::JoinHandle<()>;
#[cfg(target_family = "wasm")]
type Background = AbortHandle;

#[cfg(not(target_family = "wasm"))]
type Tasks = nanocode_executor::JoinSet<Option<RequestId>>;
#[cfg(target_family = "wasm")]
type Tasks = nanocode_sync::stream::FuturesUnordered<
    nanocode_sync::future::LocalBoxFuture<'static, Option<RequestId>>,
>;

type Flights = HashMap<RequestId, AbortHandle>;

#[cfg(not(target_family = "wasm"))]
fn spawn_background(future: impl Future<Output = ()> + Send + 'static) -> Background {
    nanocode_platform::spawn_task(future)
}

#[cfg(target_family = "wasm")]
fn spawn_background(future: impl Future<Output = ()> + 'static) -> Background {
    let (handle, registration) = AbortHandle::new_pair();
    nanocode_platform::spawn_local(async move {
        let _ = Abortable::new(future, registration).await;
    });
    handle
}

#[cfg(not(target_family = "wasm"))]
fn run_task(tasks: &mut Tasks, task: impl Future<Output = Option<RequestId>> + Send + 'static) {
    nanocode_platform::spawn_joined(tasks, task);
}

#[cfg(target_family = "wasm")]
fn run_task(tasks: &mut Tasks, task: impl Future<Output = Option<RequestId>> + 'static) {
    tasks.push(Box::pin(task));
}

#[cfg(not(target_family = "wasm"))]
async fn next_message(
    outgoing: &mut Outgoing,
    tasks: &mut Tasks,
    flights: &mut Flights,
) -> Option<Message> {
    loop {
        nanocode_sync::select! {
            Some(landed) = tasks.join_next(), if !tasks.is_empty() => {
                if let Ok(Some(id)) = landed {
                    flights.remove(&id);
                }
            }
            message = outgoing.next() => return message,
        }
    }
}

#[cfg(target_family = "wasm")]
async fn next_message(
    outgoing: &mut Outgoing,
    tasks: &mut Tasks,
    flights: &mut Flights,
) -> Option<Message> {
    std::future::poll_fn(|cx| {
        while let std::task::Poll::Ready(Some(landed)) = tasks.poll_next_unpin(cx) {
            if let Some(id) = landed {
                flights.remove(&id);
            }
        }
        outgoing.poll_next_unpin(cx)
    })
    .await
}

fn cancelled(message: &Message) -> Option<RequestId> {
    let Message::Notification {
        method,
        params: Some(params),
    } = message
    else {
        return None;
    };
    (method == CANCELLED)
        .then(|| serde_json::from_value(params.get("requestId")?.clone()).ok())
        .flatten()
}

#[cfg(not(target_family = "wasm"))]
fn stop_tasks(mut tasks: Tasks) {
    tasks.abort_all();
}

#[cfg(target_family = "wasm")]
fn stop_tasks(tasks: Tasks) {
    drop(tasks);
}

#[cfg(not(target_family = "wasm"))]
pub fn spawn(
    url: String,
    client: nanocode_http::Client,
    auth: HttpAuth,
    outgoing: Outgoing,
    inbound: Inbound,
) {
    spawn_with_options(url, client, auth, HttpOptions::default(), outgoing, inbound);
}

#[cfg(not(target_family = "wasm"))]
pub fn spawn_with_options(
    url: String,
    client: nanocode_http::Client,
    auth: HttpAuth,
    options: HttpOptions,
    outgoing: Outgoing,
    inbound: Inbound,
) {
    start(
        url,
        Client::Reqwest(client),
        auth,
        options,
        outgoing,
        inbound,
    );
}

pub fn spawn_with_sender(
    url: String,
    sender: Arc<dyn Sender>,
    headers: HeaderMap,
    auth: HttpAuth,
    outgoing: Outgoing,
    inbound: Inbound,
) {
    spawn_with_sender_options(
        url,
        sender,
        headers,
        auth,
        HttpOptions::default(),
        outgoing,
        inbound,
    );
}

pub fn spawn_with_sender_options(
    url: String,
    sender: Arc<dyn Sender>,
    headers: HeaderMap,
    auth: HttpAuth,
    options: HttpOptions,
    outgoing: Outgoing,
    inbound: Inbound,
) {
    start(
        url,
        Client::Sender { sender, headers },
        auth,
        options,
        outgoing,
        inbound,
    );
}

fn start(
    url: String,
    client: Client,
    auth: HttpAuth,
    options: HttpOptions,
    outgoing: Outgoing,
    inbound: Inbound,
) {
    let shared = Arc::new(Shared {
        url,
        client,
        auth,
        inbound,
        session: Swap::default(),
        reinitialize: SingleFlight::default(),
        listener: Slot::default(),
        options,
    });
    drop(spawn_background(drive(shared, outgoing)));
}

async fn drive(shared: Arc<Shared>, mut outgoing: Outgoing) {
    let mut tasks = Tasks::default();
    let mut flights = Flights::new();
    let mut initialized = false;
    while let Some(message) = next_message(&mut outgoing, &mut tasks, &mut flights).await {
        if !initialized {
            match &message {
                Message::Request { id, method, .. }
                    if method == INITIALIZE && shared.session.load().initialize.is_none() =>
                {
                    match shared.post_initialize(&message).await {
                        Ok((response, session_id)) => {
                            shared.session.store(Arc::new(SessionState {
                                id: session_id,
                                protocol_version: negotiated_version(&response),
                                initialize: Some(message.clone()),
                            }));
                            shared.inbound.deliver(response);
                        }
                        Err(error) => shared.inbound.fail(id, SessionError::Transport(error)),
                    }
                    continue;
                }
                Message::Notification { method, .. } if method == INITIALIZED => {
                    initialized = true;
                    let state = shared.state();
                    if let Err(error) = shared.post(&message, &state).await {
                        nanocode_trace::error!(
                            error = %TransportError::from(error),
                            "failed to send MCP initialized notification"
                        );
                        shared.inbound.close();
                        break;
                    }
                    shared.restart_listener();
                    continue;
                }
                _ => {}
            }
        }
        if let Some(flight) = cancelled(&message).and_then(|id| flights.remove(&id)) {
            flight.abort();
        }
        let (flight, registration) = AbortHandle::new_pair();
        let id = message.request_id().cloned().inspect(|id| {
            flights.insert(id.clone(), flight);
        });
        let shared = Arc::clone(&shared);
        run_task(&mut tasks, async move {
            let _ = Abortable::new(shared.dispatch(message), registration).await;
            id
        });
    }
    if let Some(listener) = shared.listener.take() {
        listener.abort();
    }
    stop_tasks(tasks);
    shared.delete_session().await;
}

fn negotiated_version(message: &Message) -> Option<HeaderValue> {
    let Message::Response { result, .. } = message else {
        return None;
    };
    result
        .get("protocolVersion")?
        .as_str()
        .and_then(|version| HeaderValue::from_str(version).ok())
}

pub(crate) fn content_type(response: &Reply) -> Option<String> {
    response
        .headers
        .get(CONTENT_TYPE)
        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
}

pub(crate) fn is_mime(content_type: Option<&str>, mime: &str) -> bool {
    content_type.is_some_and(|ct| ct.as_bytes().starts_with(mime.as_bytes()))
}

fn transport_err(message: String, unsent: bool) -> TransportError {
    if unsent {
        TransportError::unsent(message)
    } else {
        TransportError::new(message)
    }
}

#[cfg(not(target_family = "wasm"))]
fn client_error(error: &nanocode_http::Error) -> TransportError {
    transport_err(
        format!("Client error: {}", crate::error_chain(error)),
        error.is_connect() || error.is_builder(),
    )
}

fn sender_error(error: &nanocode_http::layer::Error) -> TransportError {
    transport_err(
        format!("Client error: {}", error.detail()),
        error.is_unsent(),
    )
}

fn challenge_error(response: &Reply) -> Option<TransportError> {
    let status = response.status;
    let header = response.headers.get(WWW_AUTHENTICATE)?;
    let Ok(header) = header.to_str() else {
        return Some(TransportError::with_status(
            "unexpected server response: invalid www-authenticate header value",
            status.as_u16(),
        ));
    };
    let message = match status {
        StatusCode::UNAUTHORIZED => format!("Auth required: authorization required: {header}"),
        StatusCode::FORBIDDEN => format!("Insufficient scope: insufficient scope: {header}"),
        _ => return None,
    };
    Some(TransportError::with_status(message, status.as_u16()))
}

impl Reply {
    #[cfg(not(target_family = "wasm"))]
    fn from_client(response: nanocode_http::Response) -> Self {
        let status = response.status();
        let headers = response.headers().clone();
        let body = nanocode_sync::stream::unfold(response, |mut response| async move {
            match response.chunk().await {
                Ok(Some(chunk)) => Some((Ok(chunk.to_vec()), response)),
                Ok(None) => None,
                Err(error) => Some((
                    Err(nanocode_http::layer::Error::new(crate::error_chain(&error))),
                    response,
                )),
            }
        });
        Self {
            status,
            headers,
            body: Box::pin(body),
        }
    }

    pub(crate) async fn chunk(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        self.body
            .next()
            .await
            .transpose()
            .map_err(|error| sender_error(&error))
    }

    pub(crate) async fn bytes(mut self, limit: Option<usize>) -> Result<Vec<u8>, TransportError> {
        let mut bytes = Vec::new();
        while let Some(chunk) = self.chunk().await? {
            bytes.extend_from_slice(&chunk);
            if let Some(limit) = limit.filter(|limit| bytes.len() > *limit) {
                return Err(exceeded(limit));
            }
        }
        Ok(bytes)
    }

    async fn text(self, limit: Option<usize>) -> Result<String, TransportError> {
        self.bytes(limit)
            .await
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    }
}

impl Client {
    pub(crate) async fn send(
        &self,
        method: &Method,
        url: &str,
        headers: HeaderMap,
        body: &[u8],
    ) -> Result<Reply, TransportError> {
        match self {
            #[cfg(not(target_family = "wasm"))]
            Self::Reqwest(client) => {
                let mut request = client.request(method.clone(), url).headers(headers);
                if !body.is_empty() {
                    request = request.body(body.to_vec());
                }
                request
                    .send()
                    .await
                    .map(nanocode_http::decode_response)
                    .map(Reply::from_client)
                    .map_err(|error| client_error(&error))
            }
            Self::Sender {
                sender,
                headers: defaults,
            } => {
                let mut merged = defaults.clone();
                merged.extend(headers);
                let response = sender
                    .send(Request {
                        method: method.clone(),
                        url: url.to_owned(),
                        headers: merged,
                        body: body.to_vec().into(),
                    })
                    .await
                    .map_err(|error| sender_error(&error))?;
                let (status, headers, body, _) = response.into_parts();
                Ok(Reply {
                    status,
                    headers,
                    body,
                })
            }
        }
    }
}

impl Shared {
    fn state(&self) -> SessionState {
        SessionState::clone(&self.session.load())
    }

    async fn attempt(
        &self,
        method: &Method,
        headers: &HeaderMap,
        body: &[u8],
        token: Option<&str>,
    ) -> Result<Reply, TransportError> {
        let mut headers = headers.clone();
        if let Some(token) = token {
            let mut value = HeaderValue::try_from(format!("Bearer {token}"))
                .map_err(|error| TransportError::unsent(format!("Client error: {error}")))?;
            value.set_sensitive(true);
            headers.insert(AUTHORIZATION, value);
        }
        self.client.send(method, &self.url, headers, body).await
    }

    async fn send(
        &self,
        method: &Method,
        headers: HeaderMap,
        body: &[u8],
    ) -> Result<Reply, TransportError> {
        let token = self.auth.token().await?;
        let response = self
            .attempt(method, &headers, body, token.as_deref())
            .await?;
        let Some(sent) = token
            .as_deref()
            .filter(|_| response.status == StatusCode::UNAUTHORIZED)
        else {
            return Ok(response);
        };
        let Some(refreshed) = self.auth.refresh(sent).await else {
            return Ok(response);
        };
        match refreshed {
            Ok(fresh) if fresh != sent => {
                let retried = self.attempt(method, &headers, body, Some(&fresh)).await?;
                if retried.status == StatusCode::UNAUTHORIZED {
                    self.auth.refused(&fresh).await;
                }
                Ok(retried)
            }
            Ok(_) => Ok(response),
            Err(error) => {
                nanocode_trace::debug!("token refresh after server rejection failed: {error}");
                Ok(response)
            }
        }
    }

    async fn send_json_post(
        &self,
        message: &Message,
        headers: HeaderMap,
    ) -> Result<Reply, TransportError> {
        let body = message
            .to_vec()
            .map_err(|error| TransportError::unsent(format!("Deserialize error: {error}")))?;
        let response = self
            .send(&Method::POST, post_headers(headers), &body)
            .await?;
        if let Some(error) = challenge_error(&response) {
            return Err(error);
        }
        Ok(response)
    }

    async fn handle_http_error(
        &self,
        response: Reply,
        content_type: Option<&str>,
        request_id: Option<&RequestId>,
        with_retry_info: bool,
    ) -> Result<Message, TransportError> {
        let status = response.status;
        let retry_after = with_retry_info
            .then(|| nanocode_http::layer::retry::retry_after(&response.headers))
            .flatten();
        let body = match response.text(self.options.max_response_bytes).await {
            Ok(body) => body,
            Err(error) if with_retry_info => format!("<failed to read response body: {error}>"),
            Err(_) => String::new(),
        };
        if !status.is_server_error() && is_mime(content_type, JSON_MIME_TYPE) {
            match Message::from_slice(body.as_bytes()) {
                Ok(Message::Error { id, error }) => {
                    let error = if with_retry_info {
                        error
                            .with_status(status.as_u16())
                            .with_retry_after(retry_after)
                    } else {
                        error
                    };
                    return Ok(with_request_id(Message::Error { id, error }, request_id));
                }
                parsed if with_retry_info => nanocode_trace::debug!(
                    parse_error = ?parsed.err(),
                    "HTTP {status}: JSON body is not a JSON-RPC error; returning it as a transport error"
                ),
                _ => {}
            }
        }
        Err(TransportError::with_status(
            format!("unexpected server response: HTTP {status}: {body}"),
            status.as_u16(),
        )
        .with_retry_after(retry_after))
    }

    async fn post_initialize(
        &self,
        initialize: &Message,
    ) -> Result<(Message, Option<Arc<str>>), TransportError> {
        let mut response = self.send_json_post(initialize, HeaderMap::new()).await?;
        let status = response.status;
        if matches!(status, StatusCode::ACCEPTED | StatusCode::NO_CONTENT) {
            return Err("unexpected server response: expect initialized, accepted".into());
        }
        let session_id = response
            .headers
            .get(&HEADER_SESSION_ID)
            .and_then(|value| value.to_str().ok())
            .map(Arc::from);
        let ct = content_type(&response);
        if !status.is_success() {
            let error_msg = self
                .handle_http_error(response, ct.as_deref(), initialize.request_id(), false)
                .await?;
            return Ok((error_msg, session_id));
        }
        if is_mime(ct.as_deref(), EVENT_STREAM_MIME_TYPE) {
            let mut parser = sse::Parser::new(self.event_limit());
            let mut events = Vec::new();
            let mut read = 0_usize;
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|error| TransportError::new(format!("SSE error: {error}")))?
            {
                read = read.saturating_add(chunk.len());
                if let Some(limit) = self.options.max_response_bytes.filter(|l| read > *l) {
                    return Err(exceeded(limit));
                }
                parser
                    .feed(&chunk, &mut events)
                    .map_err(|error| TransportError::new(format!("SSE error: {error}")))?;
                for event in events.drain(..) {
                    let Some(data) = event.data.filter(|d| !d.trim().is_empty()) else {
                        continue;
                    };
                    let message = Message::from_slice(data.as_bytes()).map_err(|error| {
                        TransportError::new(format!("Deserialize error: {error}"))
                    })?;
                    if message.is_response() {
                        return Ok((message, session_id));
                    }
                    nanocode_trace::debug!(
                        ?message,
                        "received message before initialize response; continuing to drain stream"
                    );
                }
            }
            return Err("unexpected server response: empty sse stream".into());
        }
        if is_mime(ct.as_deref(), JSON_MIME_TYPE) {
            let body = response.bytes(self.options.max_response_bytes).await?;
            let message = Message::from_slice(&body)
                .map_err(|error| TransportError::new(format!("Deserialize error: {error}")))?;
            return Ok((message, session_id));
        }
        Err(TransportError::new(format!(
            "Unexpected content type: {ct:?}"
        )))
    }

    async fn dispatch(self: Arc<Self>, message: Message) {
        let request_id = message.request_id().cloned();
        if let Err(error) = self.post_with_recovery(&message).await {
            match request_id {
                Some(id) => self.inbound.fail(&id, SessionError::Transport(error)),
                None => nanocode_trace::warn!(%error, "failed to send MCP message"),
            }
        }
    }

    async fn post_with_recovery(self: &Arc<Self>, message: &Message) -> Result<(), TransportError> {
        let state = self.state();
        match self.post(message, &state).await {
            Err(PostError::SessionExpired) if state.initialize.is_some() => {
                nanocode_trace::info!(
                    "session expired (HTTP 404), attempting transparent re-initialization"
                );
                let shared = Arc::clone(self);
                let stale = state.id.clone();
                self.reinitialize
                    .run(|| async move { shared.renew(stale).await })
                    .await
                    .map_err(|error| {
                        TransportError::with_status(format!("{SESSION_EXPIRED}: {error}"), 404)
                    })?;
                let state = self.state();
                self.post(message, &state)
                    .await
                    .map_err(TransportError::from)
            }
            result => result.map_err(TransportError::from),
        }
    }

    async fn renew(self: Arc<Self>, stale: Option<Arc<str>>) -> Result<(), String> {
        let state = self.state();
        if state.id != stale {
            return Ok(());
        }
        let Some(initialize) = state.initialize else {
            return Err(SESSION_EXPIRED.to_owned());
        };
        let (response, session_id) = self
            .post_initialize(&initialize)
            .await
            .map_err(|error| error.to_string())?;
        if let Message::Error { error, .. } = &response {
            return Err(format!("MCP re-initialization failed: {error}"));
        }
        let state = SessionState {
            id: session_id,
            protocol_version: negotiated_version(&response),
            initialize: Some(initialize),
        };
        self.post(&Message::notification(INITIALIZED, None), &state)
            .await
            .map_err(|error| TransportError::from(error).to_string())?;
        self.session.store(Arc::new(state));
        self.restart_listener();
        Ok(())
    }

    async fn post(
        self: &Arc<Self>,
        message: &Message,
        state: &SessionState,
    ) -> Result<(), PostError> {
        let response = self
            .send_json_post(message, session_headers(state))
            .await
            .map_err(PostError::Failed)?;
        let status = response.status;
        if matches!(status, StatusCode::ACCEPTED | StatusCode::NO_CONTENT) {
            return Ok(());
        }
        if status == StatusCode::NOT_FOUND && state.id.is_some() {
            return Err(PostError::SessionExpired);
        }
        let ct = content_type(&response);
        let empty = response
            .headers
            .get(CONTENT_LENGTH)
            .is_some_and(|l| l.as_bytes() == b"0");
        if status.is_success() && empty && !message.is_request() {
            return Ok(());
        }
        if !status.is_success() {
            let error_msg = self
                .handle_http_error(response, ct.as_deref(), message.request_id(), true)
                .await
                .map_err(PostError::Failed)?;
            self.inbound.deliver(error_msg);
            return Ok(());
        }
        if is_mime(ct.as_deref(), EVENT_STREAM_MIME_TYPE) {
            return self
                .follow_response_stream(response, message.request_id())
                .await;
        }
        if is_mime(ct.as_deref(), JSON_MIME_TYPE) {
            let body = response
                .bytes(self.options.max_response_bytes)
                .await
                .map_err(PostError::Failed)?;
            return match Message::from_slice(&body) {
                Ok(reply) => {
                    self.inbound
                        .deliver(with_request_id(reply, message.request_id()));
                    Ok(())
                }
                Err(error) if message.is_request() => Err(PostError::Failed(TransportError::new(
                    format!("Deserialize error: {error}"),
                ))),
                Err(error) => {
                    nanocode_trace::warn!(
                        "could not parse JSON response as a JSON-RPC message, treating as accepted: {error}"
                    );
                    Ok(())
                }
            };
        }
        nanocode_trace::error!("unexpected content type: {ct:?}");
        Err(PostError::Failed(TransportError::new(format!(
            "Unexpected content type: {ct:?}"
        ))))
    }

    async fn follow_response_stream(
        self: &Arc<Self>,
        mut response: Reply,
        request_id: Option<&RequestId>,
    ) -> Result<(), PostError> {
        let mut cursor = Cursor::default();
        loop {
            let end = self.consume(response, &mut cursor, true).await;
            let Some(id) = request_id else {
                return Ok(());
            };
            let wait = match end {
                StreamEnd::Response => return Ok(()),
                StreamEnd::Fatal(error) => {
                    nanocode_trace::warn!("fatal sse stream error: {error}");
                    return Err(PostError::Failed(TransportError::new(format!(
                        "{CLOSED_BEFORE_RESPONSE}: {error}"
                    ))));
                }
                _ if cursor.last_event_id.is_none() => {
                    nanocode_trace::debug!(
                        "sse response ended before an event ID was received; cannot resume"
                    );
                    return Err(PostError::Failed(CLOSED_BEFORE_RESPONSE.into()));
                }
                StreamEnd::Closed => cursor.retry.take().unwrap_or(SSE_RETRY_BASE),
                StreamEnd::Failed(error) => {
                    nanocode_trace::warn!("sse stream error: {error}");
                    Duration::ZERO
                }
            };
            response = self
                .reconnect(&mut cursor, wait, Some(id))
                .await
                .ok_or_else(|| PostError::Failed(CLOSED_BEFORE_RESPONSE.into()))?;
        }
    }

    async fn consume(
        &self,
        mut response: Reply,
        cursor: &mut Cursor,
        close_on_response: bool,
    ) -> StreamEnd {
        let mut parser = sse::Parser::new(self.event_limit());
        let mut events = Vec::new();
        let mut read = 0_usize;
        loop {
            let chunk = match response.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => return StreamEnd::Closed,
                Err(error) => return StreamEnd::Failed(error.to_string()),
            };
            read = read.saturating_add(chunk.len());
            if close_on_response
                && let Some(limit) = self.options.max_response_bytes.filter(|l| read > *l)
            {
                return StreamEnd::Fatal(exceeded(limit).to_string());
            }
            if let Err(error) = parser.feed(&chunk, &mut events) {
                return StreamEnd::Fatal(error.to_string());
            }
            for event in events.drain(..) {
                if let Some(retry) = event.retry {
                    cursor.retry = Some(Duration::from_millis(retry));
                }
                let is_message = event.is_message();
                if let Some(id) = event.id {
                    cursor.last_event_id = Some(id);
                }
                if !is_message {
                    continue;
                }
                let Some(data) = event.data else {
                    continue;
                };
                let message = match Message::from_slice(data.as_bytes()) {
                    Ok(message) => message,
                    Err(error) => {
                        nanocode_trace::debug!(
                            last_event_id = cursor.last_event_id.as_deref().unwrap_or(""),
                            "failed to deserialize server message: {error}"
                        );
                        continue;
                    }
                };
                let is_response = message.is_response();
                if !self.inbound.deliver(message) {
                    return StreamEnd::Closed;
                }
                if close_on_response && is_response {
                    let _ = timeout(RESPONSE_DRAIN_TIMEOUT, async {
                        while let Ok(Some(_)) = response.chunk().await {}
                    })
                    .await;
                    return StreamEnd::Response;
                }
            }
        }
    }

    async fn reconnect(
        &self,
        cursor: &mut Cursor,
        mut wait: Duration,
        pending: Option<&RequestId>,
    ) -> Option<Reply> {
        let mut attempt = 0_u32;
        loop {
            if !wait.is_zero() {
                sleep(wait).await;
            }
            if !self.inbound.is_alive() || pending.is_some_and(|id| !self.inbound.is_pending(id)) {
                return None;
            }
            match self.get(cursor.last_event_id.as_deref()).await {
                Ok(Some(response)) => return Some(response),
                Ok(None) => {
                    nanocode_trace::debug!("retry sse stream error: server does not support SSE")
                }
                Err(error) => nanocode_trace::debug!("retry sse stream error: {error}"),
            }
            attempt = attempt.saturating_add(1);
            let backoff = SSE_RETRY_BASE.saturating_mul(2_u32.saturating_pow(attempt));
            wait = cursor.retry.map_or(backoff, |retry| retry.max(backoff));
        }
    }

    async fn get(&self, last_event_id: Option<&str>) -> Result<Option<Reply>, String> {
        let mut headers = session_headers(&self.state());
        headers.insert(ACCEPT, HeaderValue::from_static(ACCEPT_MCP));
        if let Some(id) = last_event_id {
            let value = HeaderValue::from_str(id).map_err(|e| format!("Client error: {e}"))?;
            headers.insert(HEADER_LAST_EVENT_ID, value);
        }
        let response = self
            .send(&Method::GET, headers, &[])
            .await
            .map_err(|e| e.to_string())?;
        if response.status == StatusCode::METHOD_NOT_ALLOWED {
            return Ok(None);
        }
        if !response.status.is_success() {
            return Err(format!(
                "Client error: HTTP status {} for url ({})",
                response.status, self.url
            ));
        }
        let ct = content_type(&response);
        if !is_mime(ct.as_deref(), EVENT_STREAM_MIME_TYPE)
            && !is_mime(ct.as_deref(), JSON_MIME_TYPE)
        {
            return Err(format!("Unexpected content type: {ct:?}"));
        }
        Ok(Some(response))
    }

    fn event_limit(&self) -> usize {
        self.options
            .max_response_bytes
            .map_or(MAX_SSE_EVENT_BYTES, |l| l.min(MAX_SSE_EVENT_BYTES))
    }

    fn restart_listener(self: &Arc<Self>) {
        if let Some(previous) = self.listener.take() {
            previous.abort();
        }
        if self.options.standalone_stream
            && self.session.load().id.is_some()
            && let Some(raced) = self
                .listener
                .put(spawn_background(Arc::clone(self).listen()))
        {
            raced.abort();
        }
    }

    async fn listen(self: Arc<Self>) {
        let mut cursor = Cursor::default();
        let mut response = match self.get(None).await {
            Ok(Some(response)) => response,
            Ok(None) => {
                nanocode_trace::debug!("server doesn't support sse, skip common stream");
                return;
            }
            Err(error) => {
                nanocode_trace::error!("fail to get common stream: {error}");
                return;
            }
        };
        loop {
            let wait = match self.consume(response, &mut cursor, false).await {
                StreamEnd::Fatal(error) => {
                    nanocode_trace::warn!("sse client event stream terminated with error: {error}");
                    return;
                }
                StreamEnd::Closed | StreamEnd::Response => {
                    cursor.retry.take().unwrap_or(SSE_RETRY_BASE)
                }
                StreamEnd::Failed(error) => {
                    nanocode_trace::warn!("sse stream error: {error}");
                    Duration::ZERO
                }
            };
            let Some(next) = self.reconnect(&mut cursor, wait, None).await else {
                return;
            };
            response = next;
        }
    }

    async fn delete_session(&self) {
        let state = self.state();
        let Some(session_id) = state.id.as_deref() else {
            return;
        };
        match timeout(
            SESSION_CLEANUP_TIMEOUT,
            self.send(&Method::DELETE, session_headers(&state), &[]),
        )
        .await
        {
            Ok(Ok(r)) if r.status == StatusCode::METHOD_NOT_ALLOWED => {
                nanocode_trace::debug!("this server doesn't support deleting session");
            }
            Ok(Ok(r)) if r.status.is_success() => {
                nanocode_trace::info!(session_id, "delete session success");
            }
            Ok(Ok(r)) => nanocode_trace::error!(
                session_id,
                "fail to delete session: HTTP status {}",
                r.status
            ),
            Ok(Err(error)) => nanocode_trace::error!(session_id, "fail to delete session: {error}"),
            Err(_) => nanocode_trace::warn!(
                session_id,
                "session cleanup timed out after {SESSION_CLEANUP_TIMEOUT:?}"
            ),
        }
    }
}

fn session_headers(state: &SessionState) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if let Some(id) = &state.id
        && let Ok(value) = HeaderValue::from_str(id)
    {
        headers.insert(HEADER_SESSION_ID, value);
    }
    if let Some(version) = &state.protocol_version {
        headers.insert(HEADER_PROTOCOL_VERSION, version.clone());
    }
    headers
}

fn post_headers(mut headers: HeaderMap) -> HeaderMap {
    headers.insert(ACCEPT, HeaderValue::from_static(ACCEPT_MCP));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(JSON_MIME_TYPE));
    headers
}

fn with_request_id(message: Message, request_id: Option<&RequestId>) -> Message {
    match (message, request_id) {
        (Message::Error { id: None, error }, Some(id)) => Message::Error {
            id: Some(id.clone()),
            error,
        },
        (message, _) => message,
    }
}
