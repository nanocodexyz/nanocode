use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nanocode_executor::TcpStream;
use nanocode_http::{
    layer::retry,
    types::{HeaderMap, HeaderValue, header},
};
use nanocode_platform::timeout;
use nanocode_sync::{FutureExt, SinkExt, StreamExt, mpsc, oneshot};
use nanocode_websocket::{
    CloseCode, Error as WebSocketError, Frame, IntoClientRequest, MaybeTlsStream, Message, OpCode,
    ProtocolError, Utf8Bytes, WebSocketStream,
};

use super::{
    RetryReceipt, SendOutcome,
    deflate::{self, InflateStream},
    idle::STREAM_IDLE_TIMEOUT,
    wire::{
        CommonHeaders, HeaderErr, MAX_MESSAGE_BYTES_HEADER, RESPONSES_WEBSOCKETS_BETA,
        TURN_STATE_HEADER, header_str, turn_state_from_event, write_common_headers,
    },
};
use crate::client::{
    EncodedRequest, OpenAiAuthSnapshot, ResponsesError, connector::connect_deflate,
    monotonic_now_ns,
};

pub(crate) use crate::client::transport::wire::decode_event;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const SEND_TIMEOUT: Duration = Duration::from_secs(30);

type Socket = WebSocketStream<InflateStream<MaybeTlsStream<TcpStream>>>;
type WsResult = Result<Message, WebSocketError>;
type Batch = (Vec<WsResult>, u64, RetryReceipt);
type Cmd = (
    Message,
    oneshot::Sender<Result<SendOutcome, WebSocketError>>,
);

pub(crate) struct ConnectionMetadata {
    pub status: u16,
    pub request_id: Option<String>,
    pub server_model: Option<String>,
    pub reasoning_included: bool,
    pub turn_state: Option<String>,
}

pub(crate) struct ResponsesSocket {
    pump: SocketPump,
    turn_state: Option<String>,
    deflate: bool,
    max_message_bytes: Option<usize>,
    answered: AtomicBool,
}

pub(crate) struct ReceivedText {
    pub text: Utf8Bytes,
    pub received_ns: u64,
    pub retry_receipt: RetryReceipt,
}

struct SocketPump {
    commands: mpsc::Sender<Cmd>,
    messages: mpsc::Receiver<Batch>,
    batch: Option<(std::vec::IntoIter<WsResult>, u64, RetryReceipt)>,
    task: nanocode_executor::JoinHandle<()>,
    stopped: Arc<AtomicBool>,
}

impl ResponsesSocket {
    fn build_connect_request(
        endpoint: &str,
        auth: &OpenAiAuthSnapshot,
        session_id: &str,
        thread_id: &str,
        turn_state: Option<&str>,
        responses_lite: bool,
    ) -> Result<nanocode_http::types::Request<()>, ResponsesError> {
        let mut req = endpoint
            .into_client_request()
            .map_err(|e| ResponsesError::InvalidUrl {
                detail: e.to_string(),
            })?;
        let cfg = CommonHeaders {
            bearer: Some(auth.bearer()),
            account_id: auth.account_id(),
            fedramp: auth.is_fedramp(),
            session_id,
            thread_id,
            turn_state,
            responses_lite,
        };
        write_common_headers(req.headers_mut(), &cfg).map_err(|(kind, e)| match kind {
            HeaderErr::Auth(_) => ResponsesError::InvalidAuthorization {
                detail: e.to_string(),
            },
            HeaderErr::Session(_) => ResponsesError::InvalidSessionId {
                detail: e.to_string(),
            },
        })?;
        let h = req.headers_mut();
        h.insert(
            "openai-beta",
            HeaderValue::from_static(RESPONSES_WEBSOCKETS_BETA),
        );
        h.insert(
            "x-responsesapi-include-timing-metrics",
            HeaderValue::from_static("true"),
        );
        h.insert(
            header::SEC_WEBSOCKET_EXTENSIONS,
            HeaderValue::from_static(deflate::OFFER),
        );
        Ok(req)
    }

    pub(crate) async fn connect(
        endpoint: &str,
        auth: &OpenAiAuthSnapshot,
        session_id: &str,
        thread_id: &str,
        turn_state: Option<&str>,
        responses_lite: bool,
    ) -> Result<(Self, ConnectionMetadata), ResponsesError> {
        let req = Self::build_connect_request(
            endpoint,
            auth,
            session_id,
            thread_id,
            turn_state,
            responses_lite,
        )?;
        let (socket, response) = timeout(CONNECT_TIMEOUT, connect_deflate(req))
            .await
            .map_err(|_| ResponsesError::HandshakeTimeout {
                seconds: CONNECT_TIMEOUT.as_secs(),
            })?
            .map_err(map_handshake_error)?;
        let h = response.headers();
        let turn_state = header_str(h, TURN_STATE_HEADER);
        let meta = ConnectionMetadata {
            status: response.status().as_u16(),
            request_id: header_str(h, "x-request-id"),
            server_model: header_str(h, "openai-model"),
            reasoning_included: h.contains_key("x-reasoning-included"),
            turn_state: turn_state.clone(),
        };
        let sock = Self {
            pump: SocketPump::new(socket),
            turn_state,
            deflate: deflate::negotiated(h),
            max_message_bytes: header_str(h, MAX_MESSAGE_BYTES_HEADER).and_then(|v| v.parse().ok()),
            answered: AtomicBool::new(false),
        };
        Ok((sock, meta))
    }

    pub(crate) async fn send(
        &self,
        request: EncodedRequest,
    ) -> Result<SendOutcome, ResponsesError> {
        let text = request.into_string();
        if let Some(limit) = self.max_message_bytes
            && text.len() > limit
        {
            return Err(ResponsesError::MessageTooLarge {
                detail: format!("{} bytes over the advertised {limit}", text.len()),
            });
        }
        self.answered.store(false, Ordering::Release);
        let message = if self.deflate {
            let err = |e: &dyn std::error::Error| ResponsesError::Send {
                reconnectable: false,
                detail: format!("deflate request: {e}"),
            };
            let payload =
                nanocode_platform::spawn_blocking(move || deflate::deflate(text.as_bytes()))
                    .await
                    .map_err(|e| err(&e))?
                    .map_err(|e| err(&e))?;
            nanocode_trace::Span::current().record("request.deflate_bytes", payload.len());
            let mut frame = Frame::message(payload, OpCode::Text, true);
            frame.header_mut().rsv1 = true;
            Message::Frame(frame)
        } else {
            Message::Text(text.into())
        };
        timeout(SEND_TIMEOUT, self.pump.send(message))
            .await
            .map_err(|_| ResponsesError::SendTimeout {
                seconds: SEND_TIMEOUT.as_secs(),
            })?
            .map_err(|e| ResponsesError::Send {
                reconnectable: is_transient_ws(&e),
                detail: e.to_string(),
            })
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.pump.commands.is_closed()
    }

    pub(crate) async fn next_text(&mut self) -> Result<ReceivedText, ResponsesError> {
        loop {
            let rec = timeout(STREAM_IDLE_TIMEOUT, self.pump.next())
                .await
                .map_err(|_| ResponsesError::ReceiveTimeout {
                    seconds: STREAM_IDLE_TIMEOUT.as_secs(),
                })?
                .ok_or(ResponsesError::UnexpectedEnd)?;
            if let Some(text) = self.received_text(rec)? {
                return Ok(text);
            }
        }
    }

    pub(crate) fn try_next_text(&mut self) -> Result<Option<ReceivedText>, ResponsesError> {
        while let Some(rec) = self.pump.try_next() {
            if let Some(text) = self.received_text(rec)? {
                return Ok(Some(text));
            }
        }
        Ok(None)
    }

    fn received_text(
        &mut self,
        (msg, received_ns, retry_receipt): (WsResult, u64, RetryReceipt),
    ) -> Result<Option<ReceivedText>, ResponsesError> {
        match msg.map_err(|e| ResponsesError::Receive {
            reconnectable: is_transient_ws(&e),
            detail: e.to_string(),
        })? {
            Message::Text(text) => {
                self.answered.store(true, Ordering::Release);
                if self.turn_state.is_none() {
                    self.turn_state = turn_state_from_event(text.as_str());
                }
                Ok(Some(ReceivedText {
                    text,
                    received_ns,
                    retry_receipt,
                }))
            }
            Message::Binary(_) => Err(ResponsesError::UnexpectedBinary),
            Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => Ok(None),
            Message::Close(Some(f))
                if f.code == CloseCode::Size && !self.answered.load(Ordering::Acquire) =>
            {
                Err(ResponsesError::MessageTooLarge {
                    detail: format!("closed with code {}: {}", f.code, f.reason),
                })
            }
            Message::Close(frame) => Err(ResponsesError::Closed {
                detail: frame.map_or_else(
                    || "without a reason".to_owned(),
                    |f| format!("with code {}: {}", f.code, f.reason),
                ),
            }),
        }
    }

    #[must_use]
    pub(crate) fn turn_state(&self) -> Option<&str> {
        self.turn_state.as_deref()
    }

    pub(crate) fn reset_turn_state(&mut self) {
        self.turn_state = None;
    }
}

impl SocketPump {
    fn new(mut socket: Socket) -> Self {
        let (commands, mut cmd_rx) = mpsc::channel::<Cmd>(32);
        let (msg_tx, messages) = mpsc::channel::<Batch>(32);
        let stopped = Arc::new(AtomicBool::new(false));
        let done = Arc::clone(&stopped);
        let task = nanocode_platform::spawn_task(async move {
            loop {
                nanocode_sync::select! {
                    cmd = cmd_rx.recv() => {
                        let Some((msg, tx)) = cmd else { break; };
                        let res = socket.send(msg).await;
                        let failed = res.is_err();
                        let out = match res {
                            Ok(()) => Ok(SendOutcome::Sent),
                            Err(WebSocketError::AlreadyClosed | WebSocketError::Protocol(ProtocolError::SendAfterClosing)) => Ok(SendOutcome::Disconnected),
                            Err(e) => Err(e),
                        };
                        drop(tx.send(out));
                        if failed { break; }
                    }
                    first = socket.next() => {
                        let Some(first) = first else { break; };
                        let (ns, receipt) = (monotonic_now_ns(), RetryReceipt::now());
                        let (mut batch, mut next, mut stop) = (Vec::new(), Some(first), false);
                        while let Some(msg) = next.take() {
                            match msg {
                                Ok(Message::Ping(p)) => {
                                    if let Err(e) = socket.send(Message::Pong(p)).await {
                                        batch.push(Err(e));
                                        stop = true;
                                        break;
                                    }
                                }
                                Ok(Message::Pong(_)) => {}
                                Ok(m) => {
                                    stop = matches!(m, Message::Close(_));
                                    batch.push(Ok(m));
                                    if stop { break; }
                                }
                                Err(e) => { batch.push(Err(e)); stop = true; break; }
                            }
                            match socket.next().now_or_never() {
                                Some(Some(m)) => next = Some(m),
                                Some(None) => stop = true,
                                None => {}
                            }
                        }
                        if (!batch.is_empty() && msg_tx.send((batch, ns, receipt)).await.is_err()) || stop {
                            break;
                        }
                    }
                }
            }
            done.store(true, Ordering::Release);
        });
        Self {
            commands,
            messages,
            batch: None,
            task,
            stopped,
        }
    }

    async fn send(&self, msg: Message) -> Result<SendOutcome, WebSocketError> {
        let (tx, rx) = oneshot::channel();
        if self.commands.send((msg, tx)).await.is_err() {
            return Ok(SendOutcome::Disconnected);
        }
        match rx.await {
            Ok(res) => res,
            Err(_) if self.stopped.load(Ordering::Acquire) => Ok(SendOutcome::Disconnected),
            Err(_) => Err(WebSocketError::ConnectionClosed),
        }
    }

    async fn next(&mut self) -> Option<(WsResult, u64, RetryReceipt)> {
        if let Some(m) = self.buffered() {
            return Some(m);
        }
        let (msgs, ns, receipt) = self.messages.recv().await?;
        self.batch = Some((msgs.into_iter(), ns, receipt));
        self.buffered()
    }

    fn try_next(&mut self) -> Option<(WsResult, u64, RetryReceipt)> {
        if let Some(m) = self.buffered() {
            return Some(m);
        }
        let (msgs, ns, receipt) = self.messages.try_recv().ok()?;
        self.batch = Some((msgs.into_iter(), ns, receipt));
        self.buffered()
    }

    fn buffered(&mut self) -> Option<(WsResult, u64, RetryReceipt)> {
        let (iter, ns, receipt) = self.batch.as_mut()?;
        Some((iter.next()?, *ns, *receipt))
    }
}

impl Drop for SocketPump {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn map_handshake_error(error: WebSocketError) -> ResponsesError {
    let WebSocketError::Http(resp) = error else {
        return ResponsesError::Handshake {
            reconnectable: is_transient_ws(&error),
            detail: error.to_string(),
        };
    };
    let h = resp.headers();
    let raw = resp
        .body()
        .as_deref()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default();
    let body = if !raw.trim().is_empty() {
        raw
    } else {
        let req_id = header_str(h, "x-request-id").or_else(|| header_str(h, "x-oai-request-id"));
        let diag: Vec<_> = [
            header_str(h, "cf-ray").map(|v| format!("cf-ray={v}")),
            req_id.map(|v| format!("request-id={v}")),
            header_str(h, "x-openai-authorization-error")
                .map(|v| format!("authorization-error={v}")),
        ]
        .into_iter()
        .flatten()
        .collect();
        if diag.is_empty() {
            "empty response body".to_owned()
        } else {
            format!("empty response body ({})", diag.join(", "))
        }
    };
    ResponsesError::HandshakeRejected {
        status: resp.status().as_u16(),
        body,
        retry_after: crate::client::RetryAfter::from_headers(h),
        should_retry: retry::should_retry(h),
    }
}

fn is_transient_ws(error: &WebSocketError) -> bool {
    match error {
        WebSocketError::Io(e) => !nanocode_http::connect::untrusted_certificate(e),
        WebSocketError::ConnectionClosed
        | WebSocketError::AlreadyClosed
        | WebSocketError::Protocol(
            ProtocolError::HandshakeIncomplete
            | ProtocolError::ResetWithoutClosingHandshake
            | ProtocolError::SendAfterClosing,
        ) => true,
        _ => false,
    }
}

#[doc(hidden)]
pub fn socket_headers_for_sim(responses_lite: bool) -> Result<HeaderMap, ResponsesError> {
    let auth = OpenAiAuthSnapshot::new(
        crate::client::OpenAiAuthMode::ApiKey,
        "tok",
        Option::<&str>::None,
        false,
        0,
    );
    let req = ResponsesSocket::build_connect_request(
        "wss://api.openai.com/v1/responses",
        &auth,
        "sess",
        "thread",
        None,
        responses_lite,
    )?;
    Ok(req.headers().clone())
}
