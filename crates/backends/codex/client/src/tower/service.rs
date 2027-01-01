use std::{
    borrow::Cow,
    collections::VecDeque,
    fmt,
    num::NonZeroU32,
    ops::{Deref, DerefMut},
    sync::{Arc, OnceLock, atomic::Ordering},
    task::{Context, Poll},
    time::Duration,
};

use nanocode_hedge::{HedgeOutcome, HedgeWinner, Hedging};
use nanocode_platform::Instant;
use nanocode_sync::Actor;
use nanocode_trace::{Instrument, info_span};

use crate::client::{
    AgentEventKind, EncodedRequest, EventError, ModelConfig, OpenAiAuthMode, OpenAiAuthSnapshot,
    ResponsesError, ResponsesHistory, ResponsesTransport as Transport,
    attempt::{
        ResponsesAttempt, ResponsesAttemptKind as Kind, ResponsesOutput, ResponsesServiceResponse,
    },
    call::{Retry, Service},
    http::{HttpMetadata, ResponsesHttpStream},
    middleware::{DefaultResponsesService, ResponsesRetryPolicy},
    responses::{CreatePolicy, ResponseCreate, WarmupResponse, WarmupServerEvent},
    service_error::{FailurePhase as Phase, ResponsesServiceError as SvcErr},
    socket::{ConnectionMetadata, ReceivedText, ResponsesSocket, decode_event},
    stream::{self, ResponseEventSource},
    telemetry::{
        ApiEvent, ApiEventData, AttemptFailed, AttemptStarted, ConnectionCompleted,
        ConnectionFailed, ConnectionPurpose as Purpose, ConnectionStarted, TRANSPORT,
        display_endpoint, duration_ns, elapsed_ns,
    },
    transport::{
        OutgoingRequest, SendOutcome,
        error::Credentials,
        platform::{self, ServiceFuture},
    },
};
use crate::sim::{Mutation, mutated};

const RESPONSES_WEBSOCKET_LIFETIME: Duration = Duration::from_secs(60 * 60);

struct ConnectionState {
    socket: Option<(ResponsesSocket, Instant)>,
    spare: Option<(EstablishedConnection, Instant)>,
    turn_state: Option<String>,
    generation: u32,
    next_purpose: Purpose,
    server_reasoning_included: bool,
    logical_turn: Option<u64>,
    credentials: Credentials,
    socket_credentials: Credentials,
    socket_auth: Option<OpenAiAuthSnapshot>,
}

struct EstablishedConnection {
    socket: ResponsesSocket,
    metadata: ConnectionMetadata,
    attempt: u32,
    duration_ns: u64,
    credentials: Credentials,
    auth: OpenAiAuthSnapshot,
}

struct OpenedHttp {
    auth: OpenAiAuthSnapshot,
    buffered: VecDeque<ReceivedText>,
    metadata: HttpMetadata,
    response_headers_ns: Option<u64>,
    response: ResponsesHttpStream,
}

enum Lead {
    Hedge(
        Box<(EstablishedConnection, Instant)>,
        VecDeque<ReceivedText>,
    ),
    Primary(VecDeque<ReceivedText>),
}

struct StreamTimingMeta {
    transport: &'static str,
    started_at: Instant,
    bytes: usize,
    encode_ns: u64,
    send_ns: u64,
    connect_ns: Option<u64>,
    request_sent_ns: Option<u64>,
    response_headers_ns: Option<u64>,
    hedge: HedgeOutcome,
}

impl ConnectionState {
    const fn new() -> Self {
        Self {
            socket: None,
            spare: None,
            turn_state: None,
            generation: 0,
            next_purpose: Purpose::Initial,
            server_reasoning_included: false,
            logical_turn: None,
            credentials: Credentials::new(),
            socket_credentials: Credentials::new(),
            socket_auth: None,
        }
    }

    fn capture_turn_state(&mut self) {
        if self.turn_state.is_none() {
            self.turn_state = self
                .socket
                .as_ref()
                .and_then(|(s, _)| s.turn_state())
                .map(str::to_owned);
        }
    }

    fn invalidate(&mut self, purpose: Purpose) {
        self.capture_turn_state();
        self.socket = None;
        self.next_purpose = purpose;
    }

    fn invalidate_after_failure(&mut self, kind: Kind, transport: Transport, failure: &SvcErr) {
        if matches!(kind, Kind::Warmup) {
            self.invalidate(Purpose::WarmupFallback);
        } else if failure.retry_advice.is_some()
            || (matches!(transport, Transport::WebSocket)
                && failure.is_checkpoint_missing()
                && !mutated(Mutation::CheckpointMissingReusesSocket))
        {
            self.invalidate(Purpose::Reconnect);
        }
    }

    fn socket_needs_renewal(&self) -> bool {
        self.socket
            .as_ref()
            .is_some_and(|(s, t)| s.is_closed() || t.elapsed() >= RESPONSES_WEBSOCKET_LIFETIME)
    }

    fn enter_logical_turn(&mut self, logical_turn: u64) {
        if self.logical_turn == Some(logical_turn) {
            return;
        }
        self.logical_turn = Some(logical_turn);
        self.turn_state = None;
        if let Some((s, _)) = &mut self.socket {
            s.reset_turn_state();
        }
    }
}

struct AttemptGuard<'a> {
    connection: &'a mut ConnectionState,
    request: &'a ResponsesAttempt,
    transport: Transport,
    started_at: Instant,
    span: nanocode_trace::Span,
    completed: bool,
}

impl Deref for AttemptGuard<'_> {
    type Target = ConnectionState;
    fn deref(&self) -> &Self::Target {
        self.connection
    }
}

impl DerefMut for AttemptGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.connection
    }
}

impl Drop for AttemptGuard<'_> {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let g = if matches!(self.transport, Transport::WebSocket) {
            self.connection.invalidate(Purpose::Reconnect);
            self.connection.generation
        } else {
            0
        };
        let dur = elapsed_ns(self.started_at);
        self.span.record("status", "cancelled");
        self.span.record("otel.status_code", "ERROR");
        self.span.record("duration_ns", dur);
        let msg = "Responses attempt cancelled before a provider terminal event";
        if let Err(err) = emit_attempt_failed(
            self.request,
            dur,
            Phase::Completion,
            "cancelled",
            false,
            g,
            msg,
        ) {
            nanocode_trace::error!(
                target: "nanocode_codex",
                parent: &self.span,
                error = %err,
                "failed to emit cancelled Responses attempt event"
            );
        }
        nanocode_trace::warn!(
            target: "nanocode_codex",
            parent: &self.span,
            phase = self.request.kind.phase(),
            model.call_index = self.request.call_index,
            attempt = self.request.attempt,
            transport = self.transport.as_str(),
            connection.generation = g,
            "Responses attempt cancelled before a provider terminal event"
        );
    }
}

impl ResponseEventSource for ResponsesHttpStream {
    async fn next_text(&mut self) -> Result<ReceivedText, ResponsesError> {
        Self::next_text(self).await
    }

    fn try_next_text(&mut self) -> Result<Option<ReceivedText>, ResponsesError> {
        Self::try_next_text(self)
    }
}

#[derive(Clone)]
pub struct ResponsesService {
    config: Arc<ModelConfig>,
    connection: Arc<OnceLock<Actor<ConnectionState>>>,
    max_attempts: NonZeroU32,
    platform: platform::ServicePlatform,
}

impl ResponsesService {
    fn from_platform(config: Arc<ModelConfig>, platform: platform::ServicePlatform) -> Self {
        Self {
            config,
            connection: Arc::default(),
            max_attempts: ResponsesRetryPolicy::DEFAULT_MAX_ATTEMPTS,
            platform,
        }
    }

    #[cfg(target_family = "wasm")]
    #[must_use]
    pub(crate) fn new(config: Arc<ModelConfig>) -> Self {
        let platform = platform::ServicePlatform::new(&config);
        Self::from_platform(config, platform)
    }

    #[cfg(not(target_family = "wasm"))]
    #[must_use]
    pub(crate) fn new_with_http_client(
        config: Arc<ModelConfig>,
        http_client: nanocode_http::Client,
    ) -> Self {
        let platform = platform::ServicePlatform::with_http_client(&config, http_client);
        Self::from_platform(config, platform)
    }

    fn wrap_retry(mut self, max_attempts: NonZeroU32) -> DefaultResponsesService {
        self.max_attempts = max_attempts;
        let retry = ResponsesRetryPolicy::for_config(max_attempts, &self.config)
            .with_standard_transport_fallback(self.config.responses_transport);
        Retry::new(retry, self)
    }

    #[cfg(target_family = "wasm")]
    #[must_use]
    pub(crate) fn standard_with_max_attempts(
        config: Arc<ModelConfig>,
        max_attempts: NonZeroU32,
    ) -> DefaultResponsesService {
        Self::new(config).wrap_retry(max_attempts)
    }

    #[cfg(not(target_family = "wasm"))]
    #[must_use]
    pub(crate) fn standard_with_http_client_and_max_attempts(
        config: Arc<ModelConfig>,
        http_client: nanocode_http::Client,
        max_attempts: NonZeroU32,
    ) -> DefaultResponsesService {
        Self::new_with_http_client(config, http_client).wrap_retry(max_attempts)
    }

    #[doc(hidden)]
    pub fn reconnects_after_failure_for_sim(transport: Transport, error: ResponsesError) -> bool {
        let mut conn = ConnectionState::new();
        let failure = SvcErr::responses(error, Phase::Output, 1);
        conn.invalidate_after_failure(Kind::Generation, transport, &failure);
        matches!(conn.next_purpose, Purpose::Reconnect)
    }

    fn connection(&self) -> Result<&Actor<ConnectionState>, SvcErr> {
        if let Some(conn) = self.connection.get() {
            return Ok(conn);
        }
        let spawned = Actor::spawn(ConnectionState::new())
            .map_err(|_| SvcErr::from(ResponsesError::HostUnavailable))?;
        let _ = self.connection.set(spawned);
        self.connection
            .get()
            .ok_or_else(|| SvcErr::from(ResponsesError::HostUnavailable))
    }

    fn renew_websocket(&self, conn: &mut ConnectionState, req: &mut Cow<'_, ResponsesAttempt>) {
        conn.invalidate(Purpose::Reconnect);
        if !self.config.store_responses || mutated(Mutation::StoredWsRenewalDropsContinuation) {
            req.to_mut().force_full_replay();
        }
    }

    async fn rotate_throttled(
        &self,
        throttled: &mut Vec<Arc<str>>,
        auth: &OpenAiAuthSnapshot,
        error: &SvcErr,
        warn_msg: &'static str,
    ) -> bool {
        let Some(wait) = error.throttled_on_first_event() else {
            return false;
        };
        if throttled.contains(auth.shared_bearer()) {
            return false;
        }
        let rotated = match self.config.auth.recover_throttled(auth, wait).await {
            Ok(rotated) => rotated,
            Err(err) => {
                nanocode_trace::warn!(target: "nanocode_codex", error = %err, "{warn_msg}");
                false
            }
        };
        if rotated {
            throttled.push(Arc::clone(auth.shared_bearer()));
        }
        rotated
    }

    async fn run(
        &self,
        conn: &mut ConnectionState,
        request: &ResponsesAttempt,
        transport: Transport,
        queue_ns: u64,
    ) -> Result<ResponsesServiceResponse, SvcErr> {
        request
            .observer
            .stats
            .response_attempts
            .fetch_add(1, Ordering::Relaxed);
        let started = Instant::now();
        conn.credentials = self.gateway_credentials();
        conn.credentials.extend(&conn.socket_credentials);
        let attempt_started_ns = request.model_call_started_at.map(elapsed_ns);
        request.observer.emit(
            AgentEventKind::ModelAttemptStarted,
            AttemptStarted {
                phase: request.kind,
                model_call_index: request.call_index,
                attempt: request.attempt,
                max_attempts: request.max_attempts,
                replay_mode: request.replay_mode(),
                previous_response_id: request.previous_response_id(),
                connection_generation: conn.generation,
            },
        )?;
        let mut active = Cow::Borrowed(request);
        let mut guard = AttemptGuard {
            connection: conn,
            request,
            transport,
            started_at: started,
            span: nanocode_trace::Span::current(),
            completed: false,
        };
        let res = if matches!(transport, Transport::WebSocket) {
            Box::pin(self.run_websocket(&mut guard, &mut active, started)).await
        } else {
            self.run_https(&mut guard, request, started).await
        }
        .map_err(|e| e.with_request_input(active.as_ref()))
        .map(|mut resp| {
            if let ResponsesOutput::Generation(out) = &mut resp.output {
                out.timing.queue_ns = Some(queue_ns);
                out.timing.attempt_started_ns = attempt_started_ns;
            }
            resp
        });
        guard.completed = true;
        drop(guard);
        let res = res.map_err(|mut e| {
            e.redact(&conn.credentials);
            e
        });
        let dur = elapsed_ns(started);
        record_span_outcome(&nanocode_trace::Span::current(), res.is_ok(), dur);
        conn.capture_turn_state();
        if let Err(failure) = &res {
            conn.invalidate_after_failure(request.kind, transport, failure);
            let msg = failure.source.to_string();
            emit_attempt_failed(
                request,
                dur,
                failure.phase,
                failure.error_class(),
                failure.is_retryable() || failure.is_checkpoint_missing(),
                failure.connection_generation,
                &msg,
            )?;
        }
        res
    }

    async fn receive_stream<S: ResponseEventSource>(
        &self,
        source: &mut S,
        request: &ResponsesAttempt,
        creds: &Credentials,
        meta: StreamTimingMeta,
    ) -> Result<ResponsesOutput, SvcErr> {
        let call_index = request.call_index.ok_or_else(|| {
            SvcErr::invalid_attempt_state(
                "generation attempt did not have a model call index",
                Phase::Completion,
                0,
            )
        })?;
        let (output, stats) = match request.kind {
            Kind::Generation => {
                let mut out = stream::receive(
                    source,
                    request.freeform_calls(&self.config),
                    meta.transport,
                    &request.observer,
                    creds,
                    call_index,
                    meta.started_at,
                    request.model_call_started_at,
                )
                .await?;
                out.timing.connect_ns = meta.connect_ns;
                out.timing.encode_ns = Some(meta.encode_ns);
                out.timing.send_ns = Some(meta.send_ns);
                out.timing.request_sent_ns = meta.request_sent_ns;
                out.timing.response_headers_ns = meta.response_headers_ns;
                out.hedge = meta.hedge;
                let stats = out.pipeline_stats;
                (ResponsesOutput::Generation(out), stats)
            }
            Kind::Compaction => {
                let out = stream::receive_compaction(
                    source,
                    request.is_local_compaction(),
                    meta.transport,
                    &request.observer,
                    creds,
                    call_index,
                    meta.started_at,
                )
                .await?;
                let stats = out.pipeline_stats;
                (ResponsesOutput::Compaction(out), stats)
            }
            Kind::Warmup | Kind::Connect => {
                unreachable!("stream receive handles generation/compaction")
            }
        };
        record_pipeline_stats(
            &nanocode_trace::Span::current(),
            meta.bytes,
            meta.encode_ns,
            meta.send_ns,
            stats,
        );
        Ok(output)
    }

    async fn run_websocket(
        &self,
        conn: &mut AttemptGuard<'_>,
        req: &mut Cow<'_, ResponsesAttempt>,
        started: Instant,
    ) -> Result<ResponsesServiceResponse, SvcErr> {
        let g = conn.generation;
        let mut renewed = false;
        let mut throttled = Vec::new();
        loop {
            match self.run_websocket_once(conn, req, started).await {
                Err(e) if !renewed && g > 0 && conn.generation == g && e.can_renew_connection() => {
                    renewed = true;
                    self.renew_websocket(conn, req);
                    nanocode_trace::info!(
                        target: "nanocode_codex",
                        generation = g,
                        reason = "websocket_connection_limit_reached",
                        "renewing expired Responses connection before response progress"
                    );
                }
                Err(e) => {
                    let Some(auth) = conn.socket_auth.clone() else {
                        return Err(e);
                    };
                    if !self
                        .rotate_throttled(
                            &mut throttled,
                            &auth,
                            &e,
                            "credential rotation after a throttled first event failed",
                        )
                        .await
                    {
                        return Err(e);
                    }
                    conn.turn_state = None;
                    conn.invalidate(Purpose::Reconnect);
                    req.to_mut().force_full_replay();
                    nanocode_trace::info!(
                        target: "nanocode_codex",
                        generation = g,
                        reason = "credential_throttled",
                        "rotating to the next pooled credential before response progress"
                    );
                }
                res => return res,
            }
        }
    }

    async fn run_websocket_once(
        &self,
        conn: &mut AttemptGuard<'_>,
        req: &mut Cow<'_, ResponsesAttempt>,
        started: Instant,
    ) -> Result<ResponsesServiceResponse, SvcErr> {
        let (bytes, connect_ns, encode_ns, send_ns, sent_ns) =
            self.send_websocket(conn, req).await?;
        let req = req.as_ref();
        let (hedge, buffered) = match (req.kind, self.config.hedging.as_deref()) {
            (Kind::Generation, Some(hedging)) => self.hedge_websocket(conn, req, hedging).await?,
            _ => (HedgeOutcome::Unneeded, VecDeque::new()),
        };
        let g = conn.generation;
        record_hedge(&nanocode_trace::Span::current(), hedge);
        let creds = conn.credentials.clone();
        let socket = conn.socket.as_mut().map(|(s, _)| s).ok_or_else(|| {
            SvcErr::invalid_attempt_state(
                "request sent without an installed WebSocket",
                Phase::Send,
                g,
            )
        })?;
        let output = match req.kind {
            Kind::Warmup => ResponsesOutput::Warmup(
                receive_warmup(socket, req, &creds)
                    .await
                    .map_err(|e| e.with_connection_generation(g))?,
            ),
            Kind::Connect => ResponsesOutput::Connected,
            Kind::Generation | Kind::Compaction => self
                .receive_stream(
                    &mut stream::Primed::new(buffered, socket),
                    req,
                    &creds,
                    StreamTimingMeta {
                        transport: Transport::WebSocket.as_str(),
                        started_at: started,
                        bytes,
                        encode_ns,
                        send_ns,
                        connect_ns,
                        request_sent_ns: sent_ns,
                        response_headers_ns: None,
                        hedge,
                    },
                )
                .await
                .map_err(|e| e.with_connection_generation(g))?,
        };
        Ok(ResponsesServiceResponse {
            output,
            attempt: req.attempt,
            connection_generation: g,
            server_reasoning_included: conn.server_reasoning_included,
        })
    }

    async fn run_https(
        &self,
        conn: &mut AttemptGuard<'_>,
        req: &ResponsesAttempt,
        started: Instant,
    ) -> Result<ResponsesServiceResponse, SvcErr> {
        let mut throttled = Vec::new();
        loop {
            match self.run_https_once(conn, req, started).await {
                Err((e, Some(auth)))
                    if self
                        .rotate_throttled(
                            &mut throttled,
                            &auth,
                            &e,
                            "credential rotation after a throttled HTTPS first event failed",
                        )
                        .await =>
                {
                    conn.turn_state = None;
                    nanocode_trace::info!(
                        target: "nanocode_codex",
                        reason = "credential_throttled",
                        "rotating to the next pooled credential after HTTPS throttled first event"
                    );
                }
                Err((e, _)) => return Err(e),
                Ok(resp) => return Ok(resp),
            }
        }
    }

    async fn run_https_once(
        &self,
        conn: &mut AttemptGuard<'_>,
        req: &ResponsesAttempt,
        started: Instant,
    ) -> Result<ResponsesServiceResponse, (SvcErr, Option<OpenAiAuthSnapshot>)> {
        if matches!(req.kind, Kind::Warmup | Kind::Connect) {
            return Err((
                SvcErr::invalid_attempt_state(
                    "HTTPS Responses transport does not perform a warmup or connect request",
                    Phase::Protocol,
                    0,
                ),
                None,
            ));
        }
        let enc_started = Instant::now();
        let encoded = self
            .build_request(
                req,
                conn.turn_state.as_deref(),
                conn.generation,
                Transport::Https,
                false,
            )
            .map_err(|e| (e, None))?;
        let encode_ns = elapsed_ns(enc_started);
        let bytes = usize::try_from(encoded.bytes()).unwrap_or(usize::MAX);
        let transport = Transport::Https.as_str();
        let span = nanocode_trace::Span::current();
        if req.traces_input() {
            let input = encoded
                .input_text()
                .map_err(|e| (SvcErr::responses(e, Phase::Encode, 0), None))?;
            req.trace_input(input.as_deref());
        }
        emit_outbound(
            &span,
            req,
            transport,
            bytes,
            encode_ns,
            &encoded,
            ApiEventData::Outgoing(&encoded),
        )
        .map_err(|e| (e, None))?;
        let send_started = Instant::now();
        let turn_state = conn.turn_state.clone();
        let (hedge, opened) = if matches!(req.kind, Kind::Generation)
            && let Some(hedging) = self.config.hedging.as_deref()
        {
            let mut hedge_creds = Credentials::new();
            let g = conn.generation;
            let hedged = hedging
                .race_when(
                    req.model().as_str(),
                    Box::pin(self.open_https(
                        req,
                        &encoded,
                        &mut conn.credentials,
                        turn_state.as_deref(),
                        true,
                    )),
                    || {
                        Some(Box::pin(async {
                            let req_enc = self
                                .build_request(req, None, g, Transport::Https, true)
                                .map_err(|e| (e, false))?;
                            self.open_https(req, &req_enc, &mut hedge_creds, None, true)
                                .await
                        }))
                    },
                )
                .await;
            conn.credentials.extend(&hedge_creds);
            (
                hedged.outcome,
                hedged
                    .result
                    .map_err(|(e, sse)| (self.https_gen_err(req, e, sse), None))?,
            )
        } else {
            (
                HedgeOutcome::Unneeded,
                Box::pin(self.open_https(
                    req,
                    &encoded,
                    &mut conn.credentials,
                    turn_state.as_deref(),
                    false,
                ))
                .await
                .map_err(|(e, _)| (e, None))?,
            )
        };
        let OpenedHttp {
            auth,
            buffered,
            metadata,
            response_headers_ns,
            mut response,
        } = opened;
        record_hedge(&span, hedge);
        if conn.turn_state.is_none() {
            conn.turn_state = metadata.turn_state;
        }
        let send_ns = elapsed_ns(send_started);
        span.record("request.send.duration_ns", send_ns);
        let sse = matches!(response, ResponsesHttpStream::Sse(_));
        let output = self
            .receive_stream(
                &mut stream::Primed::new(buffered, &mut response),
                req,
                &conn.credentials,
                StreamTimingMeta {
                    transport,
                    started_at: started,
                    bytes,
                    encode_ns,
                    send_ns,
                    connect_ns: None,
                    request_sent_ns: None,
                    response_headers_ns,
                    hedge,
                },
            )
            .await
            .map_err(|e| {
                let e = if matches!(req.kind, Kind::Generation) {
                    self.https_gen_err(req, e, sse)
                } else {
                    e
                };
                (e, Some(auth.clone()))
            })?;
        Ok(ResponsesServiceResponse {
            output,
            attempt: req.attempt,
            connection_generation: 0,
            server_reasoning_included: metadata.reasoning_included,
        })
    }

    async fn open_https(
        &self,
        req: &ResponsesAttempt,
        encoded: &OutgoingRequest,
        creds: &mut Credentials,
        turn_state: Option<&str>,
        primed: bool,
    ) -> Result<OpenedHttp, (SvcErr, bool)> {
        let (sid, tid) = (req.profile.session_id(), req.profile.thread_id());
        let ((mut response, metadata), auth) = self
            .send_rotating(creds, |auth, rotated| async move {
                self.platform
                    .http()
                    .send(
                        &self.config.api_base_url,
                        &auth,
                        sid,
                        tid,
                        (!rotated).then_some(turn_state).flatten(),
                        encoded,
                    )
                    .await
            })
            .await
            .map_err(|e| (SvcErr::responses(e, Phase::Send, 0), false))?;
        let response_headers_ns = req.model_call_started_at.map(elapsed_ns);
        let buffered = if primed {
            stream::first_output(&mut response).await.map_err(|e| {
                let sse = matches!(response, ResponsesHttpStream::Sse(_));
                let mut err = SvcErr::responses(e, Phase::Receive, 0);
                if mutated(Mutation::GenerationEofBeforeSelection) {
                    err = self.https_gen_err(req, err, sse);
                }
                (err, sse)
            })?
        } else {
            VecDeque::new()
        };
        Ok(OpenedHttp {
            auth,
            buffered,
            metadata,
            response_headers_ns,
            response,
        })
    }

    fn https_gen_err(&self, req: &ResponsesAttempt, err: SvcErr, sse: bool) -> SvcErr {
        if req.host_recovery
            && sse
            && matches!(err.responses_error(), Some(ResponsesError::UnexpectedEnd))
            && let Some(host) = self.config.host_transport.as_deref()
            && !mutated(Mutation::GenerationEofRetried)
            && host.interrupt_on_premature_generation_end(req.profile.session_id())
        {
            return SvcErr::responses(
                ResponsesError::Interrupted {
                    detail: "the Responses stream ended before its final event".to_owned(),
                },
                err.phase,
                err.connection_generation,
            );
        }
        err
    }

    async fn hedge_websocket(
        &self,
        conn: &mut ConnectionState,
        req: &ResponsesAttempt,
        hedging: &Hedging,
    ) -> Result<(HedgeOutcome, VecDeque<ReceivedText>), SvcErr> {
        let g = conn.generation;
        let next_gen = g + 1;
        let spare = conn
            .spare
            .take()
            .filter(|(s, t)| !s.socket.is_closed() && t.elapsed() < RESPONSES_WEBSOCKET_LIFETIME);
        let Some((socket, _)) = conn.socket.as_mut() else {
            return Err(SvcErr::invalid_attempt_state(
                "request sent without an installed WebSocket",
                Phase::Send,
                g,
            ));
        };
        let (ready, mut prepared) = nanocode_sync::oneshot::channel();
        let primary = async {
            let output = async {
                stream::first_output(socket)
                    .await
                    .map(Lead::Primary)
                    .map_err(|e| SvcErr::responses(e, Phase::Receive, g))
            };
            let prepare = async {
                let spare = match spare {
                    Some(spare) => Ok(spare),
                    None => {
                        let t = Instant::now();
                        self.establish_connection(req, Purpose::Hedge, next_gen, None)
                            .await
                            .map(|est| (est, t))
                    }
                };
                let _ = ready.send(spare);
            };
            let mut output = std::pin::pin!(output);
            let mut prepare = std::pin::pin!(prepare);
            nanocode_sync::select! {
                result = output.as_mut() => result,
                () = prepare.as_mut() => output.await,
            }
        };
        let pending = &mut prepared;
        let hedged = hedging
            .race_when(req.model().as_str(), Box::pin(primary), || {
                Some(Box::pin(async move {
                    let (mut est, connected_at) = pending.await.map_err(|_| {
                        SvcErr::invalid_attempt_state(
                            "hedge connection ended before it was established",
                            Phase::Connect,
                            next_gen,
                        )
                    })??;
                    let mut replay = req.clone();
                    replay.force_full_replay();
                    let encoded = self.encode_websocket(None, next_gen, &replay, true).await?;
                    replay.trace_encoded_input(encoded.json());
                    let outcome = est
                        .socket
                        .send(encoded)
                        .await
                        .map_err(|e| SvcErr::responses(e, Phase::Send, next_gen))?;
                    if matches!(outcome, SendOutcome::Disconnected) {
                        return Err(SvcErr::responses(
                            ResponsesError::Closed {
                                detail: "before hedged request dispatch".to_owned(),
                            },
                            Phase::Send,
                            next_gen,
                        ));
                    }
                    let buffered = stream::first_output(&mut est.socket)
                        .await
                        .map_err(|e| SvcErr::responses(e, Phase::Receive, next_gen))?;
                    Ok(Lead::Hedge(Box::new((est, connected_at)), buffered))
                }))
            })
            .await;
        let unused = prepared.try_recv();
        match hedged.result? {
            Lead::Primary(buffered) => {
                if let Ok(Ok(spare)) = unused {
                    conn.spare = Some(spare);
                }
                Ok((hedged.outcome, buffered))
            }
            Lead::Hedge(est, buffered) => {
                let (est, connected_at) = *est;
                conn.invalidate(Purpose::Hedge);
                conn.turn_state = None;
                Self::install(conn, req, est, Purpose::Hedge, connected_at)?;
                Ok((hedged.outcome, buffered))
            }
        }
    }

    async fn send_websocket(
        &self,
        conn: &mut ConnectionState,
        req: &mut Cow<'_, ResponsesAttempt>,
    ) -> Result<(usize, Option<u64>, u64, u64, Option<u64>), SvcErr> {
        let mut reused = conn.socket.is_some();
        let mut connect_ns = None;
        if conn.socket_needs_renewal() {
            self.renew_websocket(conn, req);
            reused = false;
        }
        loop {
            if conn.socket.is_none() {
                connect_ns = Some(self.connect(conn, req.as_ref()).await?);
            }
            let g = conn.generation;
            let enc_started = Instant::now();
            let encoded = self
                .encode_websocket(conn.turn_state.as_deref(), g, req.as_ref(), false)
                .await?;
            let encode_ns = elapsed_ns(enc_started);
            let bytes = encoded.json().len();
            let span = nanocode_trace::Span::current();
            req.trace_encoded_input(encoded.json());
            emit_outbound(
                &span,
                req,
                TRANSPORT,
                bytes,
                encode_ns,
                &encoded.json(),
                ApiEventData::Encoded(encoded.json()),
            )?;
            let socket = conn.socket.as_mut().map(|(s, _)| s).ok_or_else(|| {
                SvcErr::invalid_attempt_state(
                    "connection completed without installing a WebSocket",
                    Phase::Connect,
                    g,
                )
            })?;
            span.record("replay.mode", req.replay_mode());
            span.record("model.input.item_count", req.input_item_count());
            let send_started = Instant::now();
            let outcome = socket
                .send(encoded)
                .await
                .map_err(|e| SvcErr::responses(e, Phase::Send, g))?;
            let send_ns = elapsed_ns(send_started);
            span.record("request.send.duration_ns", send_ns);
            match outcome {
                SendOutcome::Sent => {
                    return Ok((
                        bytes,
                        connect_ns,
                        encode_ns,
                        send_ns,
                        req.model_call_started_at.map(elapsed_ns),
                    ));
                }
                SendOutcome::Disconnected if reused => {
                    conn.invalidate(Purpose::Reconnect);
                    req.to_mut().force_full_replay();
                    reused = false;
                }
                SendOutcome::Disconnected => {
                    return Err(SvcErr::responses(
                        ResponsesError::Closed {
                            detail: "before request dispatch".to_owned(),
                        },
                        Phase::Send,
                        g,
                    ));
                }
            }
        }
    }

    async fn encode_websocket(
        &self,
        turn_state: Option<&str>,
        g: u32,
        req: &ResponsesAttempt,
        hedge: bool,
    ) -> Result<EncodedRequest, SvcErr> {
        let outgoing = self.build_request(req, turn_state, g, Transport::WebSocket, hedge)?;
        let fail = |e| SvcErr::responses(e, Phase::Encode, g);
        let bytes = outgoing.bytes();
        if let Some(limit) = self.config.websocket_message_bytes_max
            && bytes > limit
        {
            return Err(fail(ResponsesError::MessageTooLarge {
                detail: format!("{bytes} bytes over the configured {limit}-byte message limit"),
            }));
        }
        let reservation = self
            .config
            .memory_budget
            .reserve(bytes)
            .await
            .map_err(|e| {
                fail(ResponsesError::MessageTooLarge {
                    detail: e.to_string(),
                })
            })?;
        outgoing.into_encoded(reservation).map_err(fail)
    }

    fn build_request(
        &self,
        req: &ResponsesAttempt,
        turn_state: Option<&str>,
        g: u32,
        transport: Transport,
        hedge: bool,
    ) -> Result<OutgoingRequest, SvcErr> {
        if matches!(req.kind, Kind::Compaction)
            && !req.is_local_compaction()
            && let Some(gw) = self.config.responses_gateway.as_deref()
            && !gw.supports_inline_compaction()
        {
            return Err(SvcErr::responses(
                ResponsesError::GatewayUnsupported {
                    gateway: gw.name(),
                    operation: "Codex compaction requests (compaction_trigger input and compaction output items)",
                },
                Phase::Encode,
                g,
            ));
        }
        let encoded = match req.kind {
            Kind::Warmup => ResponseCreate::warmup(
                &self.config,
                req.model(),
                req.thinking(),
                req.service_tier(),
                &req.profile,
                turn_state,
            )
            .map_err(ResponsesError::EncodeRequest)
            .and_then(|c| OutgoingRequest::planned(&c)),
            Kind::Connect => {
                return Err(SvcErr::invalid_attempt_state(
                    "a connect attempt does not encode a request",
                    Phase::Encode,
                    g,
                ));
            }
            Kind::Generation | Kind::Compaction => {
                let policy =
                    CreatePolicy::new(transport, req.model(), req.thinking(), req.service_tier());
                ResponseCreate::render(
                    &self.config,
                    if hedge { policy.hedged() } else { policy },
                    req.canonical_input(),
                    req.continuation(),
                    &req.profile,
                    turn_state,
                )
                .map_err(ResponsesError::EncodeRequest)
                .and_then(|c| {
                    OutgoingRequest::planned(&if req.is_local_compaction() {
                        c.with_tool_choice_none()
                    } else {
                        c
                    })
                })
            }
        };
        encoded.map_err(|e| SvcErr::responses(e, Phase::Encode, g))
    }

    async fn connect(
        &self,
        conn: &mut ConnectionState,
        req: &ResponsesAttempt,
    ) -> Result<u64, SvcErr> {
        let (purpose, g, connected_at) = (conn.next_purpose, conn.generation + 1, Instant::now());
        let est = self
            .establish_connection(req, purpose, g, conn.turn_state.as_deref())
            .await?;
        Self::install(conn, req, est, purpose, connected_at)
    }

    fn install(
        conn: &mut ConnectionState,
        req: &ResponsesAttempt,
        est: EstablishedConnection,
        purpose: Purpose,
        connected_at: Instant,
    ) -> Result<u64, SvcErr> {
        conn.credentials.extend(&est.credentials);
        conn.socket_credentials = est.credentials;
        conn.socket_auth = Some(est.auth);
        conn.generation += 1;
        conn.next_purpose = Purpose::Reconnect;
        if matches!(purpose, Purpose::Reconnect | Purpose::WarmupFallback) {
            req.observer
                .stats
                .websocket_reconnects
                .fetch_add(1, Ordering::Relaxed);
        }
        if est.metadata.turn_state.is_some() {
            conn.turn_state.clone_from(&est.metadata.turn_state);
        }
        conn.server_reasoning_included |= est.metadata.reasoning_included;
        req.observer.emit(
            AgentEventKind::ModelConnectionCompleted,
            ConnectionCompleted {
                transport: TRANSPORT,
                attempt: est.attempt,
                purpose,
                duration_ns: est.duration_ns,
                http_status: est.metadata.status,
                request_id: est.metadata.request_id.as_deref(),
                server_model: est.metadata.server_model.as_deref(),
                server_reasoning_included: est.metadata.reasoning_included,
                connection_generation: conn.generation,
            },
        )?;
        conn.socket = Some((est.socket, connected_at));
        Ok(est.duration_ns)
    }

    async fn establish_connection(
        &self,
        req: &ResponsesAttempt,
        purpose: Purpose,
        g: u32,
        turn_state: Option<&str>,
    ) -> Result<EstablishedConnection, SvcErr> {
        let started = Instant::now();
        let attempt = req
            .observer
            .stats
            .connection_attempts
            .fetch_add(1, Ordering::Relaxed)
            + 1;
        req.observer.emit(
            AgentEventKind::ModelConnectionStarted,
            ConnectionStarted {
                transport: TRANSPORT,
                websocket_url: display_endpoint(&self.config.websocket_url),
                attempt,
                purpose,
                connection_generation: g,
            },
        )?;
        let span = info_span!(
            target: "nanocode_codex",
            "responses.connect",
            otel.kind = "client",
            otel.status_code = nanocode_trace::field::Empty,
            purpose = ?purpose,
            connection.generation = g,
            status = nanocode_trace::field::Empty,
            duration_ns = nanocode_trace::field::Empty,
        );
        let mut creds = Credentials::new();
        let (sid, tid) = (req.profile.session_id(), req.profile.thread_id());
        let res = self
            .send_rotating(&mut creds, |auth, rotated| async move {
                platform::connect_socket(
                    &self.platform,
                    &self.config,
                    &auth,
                    sid,
                    tid,
                    (!rotated).then_some(turn_state).flatten(),
                )
                .await
            })
            .instrument(span.clone())
            .await;
        let dur = duration_ns(started.elapsed());
        record_span_outcome(&span, res.is_ok(), dur);
        req.observer
            .stats
            .connection_duration_ns
            .fetch_add(dur, Ordering::Relaxed);
        let ((socket, metadata), auth) = match res {
            Ok(conn) => conn,
            Err(mut err) => {
                let mut redaction = self.gateway_credentials();
                redaction.extend(&creds);
                err.redact(&redaction);
                let msg = err.to_string();
                req.observer.emit(
                    AgentEventKind::ModelConnectionFailed,
                    ConnectionFailed {
                        transport: TRANSPORT,
                        attempt,
                        purpose,
                        duration_ns: dur,
                        error: &msg,
                        connection_generation: g,
                    },
                )?;
                return Err(SvcErr::responses(err, Phase::Connect, g.saturating_sub(1)));
            }
        };
        Ok(EstablishedConnection {
            socket,
            metadata,
            attempt,
            duration_ns: dur,
            credentials: creds,
            auth,
        })
    }

    fn gateway_credentials(&self) -> Credentials {
        let mut creds = Credentials::new();
        if let Some(gw) = self.config.responses_gateway.as_deref() {
            for h in gw.headers() {
                if let Some(secret) = h.secret_value() {
                    creds.insert(secret);
                }
            }
        }
        creds
    }

    async fn send_rotating<T, Sent: Future<Output = Result<T, ResponsesError>>>(
        &self,
        creds: &mut Credentials,
        mut send: impl FnMut(OpenAiAuthSnapshot, bool) -> Sent,
    ) -> Result<(T, OpenAiAuthSnapshot), ResponsesError> {
        let auth_err = |e: crate::client::OpenAiAuthError| ResponsesError::Authorization {
            detail: e.to_string(),
        };
        let mut throttled = Vec::new();
        let mut unauthorized_retried = false;
        let mut rotated = false;
        loop {
            let auth = self.config.auth.snapshot().await.map_err(auth_err)?;
            creds.insert(auth.shared_bearer());
            let err = match send(auth.clone(), rotated).await {
                Ok(v) => return Ok((v, auth)),
                Err(e) => e,
            };
            if matches!(
                err,
                ResponsesError::HttpRejected { status: 401, .. }
                    | ResponsesError::HandshakeRejected { status: 401, .. }
            ) && auth.mode() == OpenAiAuthMode::ChatGpt
                && !unauthorized_retried
            {
                self.config
                    .auth
                    .recover_unauthorized(&auth)
                    .await
                    .map_err(auth_err)?;
                unauthorized_retried = true;
                rotated = true;
                continue;
            }
            let Some(wait) = err.throttled_for() else {
                return Err(err);
            };
            if throttled.contains(auth.shared_bearer())
                || !self
                    .config
                    .auth
                    .recover_throttled(&auth, wait)
                    .await
                    .map_err(auth_err)?
            {
                return Err(err);
            }
            throttled.push(Arc::clone(auth.shared_bearer()));
            rotated = true;
        }
    }

    async fn attempt(
        self,
        conn: &mut ConnectionState,
        mut req: ResponsesAttempt,
        queued_at: Instant,
    ) -> Result<ResponsesServiceResponse, SvcErr> {
        let queue_ns = elapsed_ns(queued_at);
        let span = nanocode_trace::Span::current();
        span.record("request.queue.duration_ns", queue_ns);
        conn.enter_logical_turn(req.logical_turn);
        let anthropic =
            crate::client::transport::anthropic::is_anthropic_model(req.model().as_str());
        let transport = if anthropic {
            Transport::Https
        } else {
            req.effective_transport(self.config.responses_transport)
        };
        span.record("transport", transport.as_str());
        if matches!(transport, Transport::Https) && conn.socket.is_some() {
            conn.capture_turn_state();
            conn.socket = None;
        }
        if matches!(transport, Transport::WebSocket) && conn.socket_needs_renewal() {
            conn.invalidate(Purpose::Reconnect);
        }
        if matches!(req.kind, Kind::Connect) {
            if matches!(transport, Transport::Https) && !anthropic {
                self.platform
                    .http()
                    .preconnect(&self.config.api_base_url)
                    .await
                    .map_err(|e| SvcErr::responses(e, Phase::Send, conn.generation))?;
            }
            if matches!(transport, Transport::WebSocket)
                && conn.socket.is_none()
                && let Err(e) = Box::pin(self.connect(conn, &req)).await
            {
                if matches!(
                    e.responses_error(),
                    Some(ResponsesError::HandshakeRejected {
                        status: 426,
                        should_retry: None | Some(true),
                        ..
                    })
                ) && req.activate_https_fallback()
                {
                    nanocode_trace::warn!(
                        target: "nanocode_codex",
                        previous_transport = "responses_websocket_v2",
                        next_transport = "responses_https_sse",
                        reason = "upgrade_required",
                        phase = req.kind.phase(),
                        model.call_index = req.call_index,
                        attempt = req.attempt,
                        "falling back from WebSocket to HTTPS Responses transport"
                    );
                }
                return Err(e);
            }
            return Ok(ResponsesServiceResponse {
                output: ResponsesOutput::Connected,
                attempt: req.attempt,
                connection_generation: conn.generation,
                server_reasoning_included: conn.server_reasoning_included,
            });
        }
        if anthropic
            || ((matches!(self.config.responses_history, ResponsesHistory::FullReplay)
                || (matches!(transport, Transport::Https) && !self.config.store_responses))
                && !mutated(Mutation::StoreFalseKeepsContinuation))
            || (matches!(transport, Transport::WebSocket)
                && conn.socket.is_none()
                && conn.generation > 0)
        {
            req.force_full_replay();
        }
        span.record("replay.mode", req.replay_mode());
        span.record("model.input.item_count", req.input_item_count());
        self.run(conn, &req, transport, queue_ns).await
    }
}

impl Service<ResponsesAttempt> for ResponsesService {
    type Response = ResponsesServiceResponse;
    type Error = SvcErr;
    type Future = ServiceFuture;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, mut req: ResponsesAttempt) -> Self::Future {
        req.limit_attempts(self.max_attempts);
        req.observer.events = req
            .observer
            .events
            .with_raw_api_events(self.config.raw_api_events);
        req.observer.raw_api_events = self.config.raw_api_events;
        req.observer.tool_input_deltas = self.config.tool_input_deltas;
        let service = self.clone();
        let parent = nanocode_trace::Span::current();
        Box::pin(async move {
            let span = info_span!(
                target: "nanocode_codex",
                parent: &parent,
                "responses.attempt",
                otel.kind = "client",
                otel.status_code = nanocode_trace::field::Empty,
                phase = req.kind.phase(),
                model.call_index = req.call_index,
                attempt = req.attempt,
                max_attempts = req.max_attempts,
                transport = nanocode_trace::field::Empty,
                replay.mode = nanocode_trace::field::Empty,
                model.input.item_count = nanocode_trace::field::Empty,
                request.queue.duration_ns = nanocode_trace::field::Empty,
                request.bytes = nanocode_trace::field::Empty,
                request.zstd_bytes = nanocode_trace::field::Empty,
                request.deflate_bytes = nanocode_trace::field::Empty,
                request.encode.duration_ns = nanocode_trace::field::Empty,
                request.send.duration_ns = nanocode_trace::field::Empty,
                response.event.count = nanocode_trace::field::Empty,
                response.bytes = nanocode_trace::field::Empty,
                response.receive.wait_duration_ns = nanocode_trace::field::Empty,
                response.parse.duration_ns = nanocode_trace::field::Empty,
                response.emit.duration_ns = nanocode_trace::field::Empty,
                response.decode.duration_ns = nanocode_trace::field::Empty,
                response.socket_queue.duration_ns = nanocode_trace::field::Empty,
                response.display_delta.count = nanocode_trace::field::Empty,
                response.display_delta.bytes = nanocode_trace::field::Empty,
                response.inter_delta_gap.max_ns = nanocode_trace::field::Empty,
                response.inter_delta_stall_50ms.count = nanocode_trace::field::Empty,
                response.inter_delta_stall_100ms.count = nanocode_trace::field::Empty,
                response.inter_delta_stall_250ms.count = nanocode_trace::field::Empty,
                hedge.deadline_ns = nanocode_trace::field::Empty,
                hedge.first_byte_ns = nanocode_trace::field::Empty,
                hedge.status = nanocode_trace::field::Empty,
                hedge.winner = nanocode_trace::field::Empty,
                status = nanocode_trace::field::Empty,
                duration_ns = nanocode_trace::field::Empty,
            );
            let queued = Instant::now();
            let conn = service.connection()?.clone();
            let origin = req.origin.clone();
            conn.run(move |c| {
                Box::pin(origin.scope(service.attempt(c, req, queued).instrument(span)))
            })
            .await
            .map_err(|_| {
                SvcErr::from(ResponsesError::Closed {
                    detail: "because its connection owner stopped".to_owned(),
                })
            })?
        })
    }
}

fn record_span_outcome(span: &nanocode_trace::Span, ok: bool, dur: u64) {
    span.record("status", if ok { "completed" } else { "failed" });
    span.record("otel.status_code", if ok { "OK" } else { "ERROR" });
    span.record("duration_ns", dur);
}

#[allow(clippy::too_many_arguments)]
fn emit_attempt_failed(
    req: &ResponsesAttempt,
    duration_ns: u64,
    failure_phase: Phase,
    error_class: &'static str,
    retryable: bool,
    connection_generation: u32,
    error: &str,
) -> Result<(), EventError> {
    req.observer.emit(
        AgentEventKind::ModelAttemptFailed,
        AttemptFailed {
            phase: req.kind,
            model_call_index: req.call_index,
            attempt: req.attempt,
            max_attempts: req.max_attempts,
            duration_ns,
            failure_phase,
            error_class,
            retryable,
            connection_generation,
            error,
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn emit_outbound(
    span: &nanocode_trace::Span,
    req: &ResponsesAttempt,
    transport: &'static str,
    bytes: usize,
    encode_ns: u64,
    body: &dyn fmt::Display,
    event: ApiEventData<'_>,
) -> Result<(), SvcErr> {
    span.record("request.bytes", bytes);
    span.record("request.encode.duration_ns", encode_ns);
    nanocode_trace::trace!(
        target: "nanocode_codex",
        direction = "outbound",
        transport,
        phase = req.kind.phase(),
        model.call_index = req.call_index,
        api.request = %body,
        "OpenAI Responses API request"
    );
    req.observer
        .emit(
            AgentEventKind::ApiEvent,
            ApiEvent {
                direction: "outbound",
                transport,
                phase: req.kind.phase(),
                model_call_index: req.call_index,
                event,
            },
        )
        .map_err(SvcErr::from)
}

fn record_hedge(span: &nanocode_trace::Span, hedge: HedgeOutcome) {
    let (status, deadline) = match hedge {
        HedgeOutcome::Capped { deadline_ns } => ("capped", Some(deadline_ns)),
        HedgeOutcome::Dispatched {
            deadline_ns,
            hedge_first_byte_ns,
            winner,
        } => {
            if let Some(ns) = hedge_first_byte_ns {
                span.record("hedge.first_byte_ns", ns);
            }
            span.record(
                "hedge.winner",
                match winner {
                    HedgeWinner::Hedge => "hedge",
                    HedgeWinner::Primary => "primary",
                },
            );
            ("dispatched", Some(deadline_ns))
        }
        HedgeOutcome::Throttled { deadline_ns } => ("throttled", Some(deadline_ns)),
        HedgeOutcome::Unestimated => ("unestimated", None),
        HedgeOutcome::Unneeded => return,
    };
    span.record("hedge.status", status);
    if let Some(ns) = deadline {
        span.record("hedge.deadline_ns", ns);
    }
}

fn record_pipeline_stats(
    span: &nanocode_trace::Span,
    bytes: usize,
    encode_ns: u64,
    send_ns: u64,
    s: stream::ResponsePipelineStats,
) {
    for (k, v) in [
        ("response.event.count", s.event_count),
        ("response.bytes", s.event_bytes),
        (
            "response.receive.wait_duration_ns",
            s.receive_wait_duration_ns,
        ),
        ("response.parse.duration_ns", s.parse_duration_ns),
        ("response.emit.duration_ns", s.emit_duration_ns),
        ("response.decode.duration_ns", s.decode_duration_ns),
        (
            "response.socket_queue.duration_ns",
            s.socket_queue_duration_ns,
        ),
        ("response.display_delta.count", s.display_delta_count),
        ("response.display_delta.bytes", s.display_delta_bytes),
        ("response.inter_delta_gap.max_ns", s.inter_delta_gap_max_ns),
        (
            "response.inter_delta_stall_50ms.count",
            s.inter_delta_stall_50ms_count,
        ),
        (
            "response.inter_delta_stall_100ms.count",
            s.inter_delta_stall_100ms_count,
        ),
        (
            "response.inter_delta_stall_250ms.count",
            s.inter_delta_stall_250ms_count,
        ),
    ] {
        span.record(k, v);
    }
    nanocode_trace::info!(
        target: "nanocode_codex",
        stage = "responses.pipeline.completed",
        request.bytes = bytes,
        request.encode.duration_ns = encode_ns,
        request.send.duration_ns = send_ns,
        response.event.count = s.event_count,
        response.bytes = s.event_bytes,
        response.receive.wait_duration_ns = s.receive_wait_duration_ns,
        response.parse.duration_ns = s.parse_duration_ns,
        response.emit.duration_ns = s.emit_duration_ns,
        response.decode.duration_ns = s.decode_duration_ns,
        response.socket_queue.duration_ns = s.socket_queue_duration_ns,
        response.display_delta.count = s.display_delta_count,
        response.display_delta.bytes = s.display_delta_bytes,
        response.inter_delta_gap.duration_ns = s.inter_delta_gap_duration_ns,
        response.inter_delta_gap.max_ns = s.inter_delta_gap_max_ns,
        response.inter_delta_stall_50ms.count = s.inter_delta_stall_50ms_count,
        response.inter_delta_stall_100ms.count = s.inter_delta_stall_100ms_count,
        response.inter_delta_stall_250ms.count = s.inter_delta_stall_250ms_count,
        "Responses attempt pipeline timing"
    );
}

async fn receive_warmup(
    socket: &mut ResponsesSocket,
    req: &ResponsesAttempt,
    creds: &Credentials,
) -> Result<WarmupResponse, SvcErr> {
    let mut first = true;
    loop {
        let received = socket.next_text().await?;
        let parsed = decode_event::<WarmupServerEvent>(received.text.as_str())?;
        let raw = creds.redact(parsed.raw);
        let raw = raw.as_ref();
        nanocode_trace::trace!(
            target: "nanocode_codex",
            direction = "inbound",
            transport = TRANSPORT,
            phase = "warmup",
            api.event = %raw,
            "OpenAI Responses API event"
        );
        req.observer.events.emit_with_source_sequence(
            AgentEventKind::ApiEvent,
            ApiEvent {
                direction: "inbound",
                transport: TRANSPORT,
                phase: "warmup",
                model_call_index: None,
                event: ApiEventData::Received(raw),
            },
            Some(received.received_ns),
        )?;
        match parsed.decoded? {
            WarmupServerEvent::Completed { response } => return Ok(response),
            WarmupServerEvent::Error
            | WarmupServerEvent::Failed
            | WarmupServerEvent::Incomplete => {
                return Err(SvcErr::from(ResponsesError::api_event(raw.to_owned()))
                    .with_connection_renewal(first));
            }
            WarmupServerEvent::Created { response } => drop(response.id),
            WarmupServerEvent::Other => {}
        }
        first = false;
    }
}
