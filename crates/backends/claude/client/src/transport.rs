pub mod host;

#[cfg(not(target_family = "wasm"))]
use nanocode_http::types::header::{ACCEPT_ENCODING, CONTENT_ENCODING};
use nanocode_http::types::{HeaderMap, HeaderValue, Method, header::CONTENT_TYPE};

pub use host::{
    HttpBody, HttpError, HttpFuture, HttpRequest, HttpResponse, HttpTransport, SenderTransport,
};
pub use nanocode_http::layer::{self, Layer};

#[cfg(not(target_family = "wasm"))]
pub type HttpClient = nanocode_http::Client;
#[cfg(target_family = "wasm")]
pub use host::HttpClient;

pub(crate) const fn is_transient(error: &HttpError) -> bool {
    matches!(
        error,
        HttpError::Transport {
            retryable: true,
            ..
        } | HttpError::Transport { timeout: true, .. }
    )
}

fn default_headers(headers: &mut HeaderMap, anthropic_version: bool) {
    if anthropic_version {
        headers
            .entry("anthropic-version")
            .or_insert(HeaderValue::from_static(crate::ANTHROPIC_VERSION));
    }
    headers
        .entry(CONTENT_TYPE)
        .or_insert(HeaderValue::from_static("application/json"));
}

#[cfg(not(target_family = "wasm"))]
pub(crate) const HTTP1_HEADER_ORDER: &[&str] = &[
    "Accept",
    "Authorization",
    "Content-Type",
    "User-Agent",
    "X-Claude-Code-Session-Id",
    "X-Stainless-Arch",
    "X-Stainless-Lang",
    "X-Stainless-OS",
    "X-Stainless-Package-Version",
    "X-Stainless-Retry-Count",
    "X-Stainless-Runtime",
    "X-Stainless-Runtime-Version",
    "X-Stainless-Timeout",
    "anthropic-beta",
    "anthropic-dangerous-direct-browser-access",
    "anthropic-version",
    "x-api-key",
    "x-app",
    "x-claude-1p-request-class",
    "x-claude-code-prompt-id",
    "x-claude-code-request-class",
    "x-claude-code-sandy-plover",
    "x-client-request-id",
    "Content-Encoding",
    "Connection",
    "Host",
    "Accept-Encoding",
    "Content-Length",
];

#[cfg(not(target_family = "wasm"))]
const GZIP_LEVEL: u32 = 2;
#[cfg(not(target_family = "wasm"))]
const GZIP_PADDING_LENGTHS: usize = 257;

#[cfg(not(target_family = "wasm"))]
pub(crate) async fn post(
    client: &HttpClient,
    endpoint: &str,
    mut headers: HeaderMap,
    body: layer::RequestBody,
    gzip: bool,
    anthropic_version: bool,
    layer: Option<&dyn Layer>,
) -> Result<HttpResponse, HttpError> {
    assert!(!gzip || body.as_bytes().is_some());
    headers
        .entry(ACCEPT_ENCODING)
        .or_insert(HeaderValue::from_static("gzip, deflate, br, zstd"));
    let span = nanocode_trace::Span::current();
    span.record("request.bytes", body.length());
    let body = if let Some(bytes) = body.as_bytes().filter(|_| gzip) {
        let padded = gzip_padded(bytes)?;
        let encoded =
            nanocode_platform::spawn_blocking(move || nanocode_http::gzip(&padded, GZIP_LEVEL))
                .await
                .map_err(|e| encode_error(&e))?
                .map_err(|e| encode_error(&e))?;
        span.record("request.gzip_bytes", encoded.len());
        headers.insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        nanocode_http::Body::from(encoded)
    } else {
        nanocode_http::Body::from(body)
    };
    default_headers(&mut headers, anthropic_version);
    let req = client
        .post(endpoint)
        .headers(headers)
        .body(body)
        .build()
        .map_err(client_error)?;
    let Some(layer) = layer else {
        return send_client(client, req)
            .await
            .map(HttpResponse::from_layer)
            .map_err(HttpError::from);
    };
    let req = layer::Request {
        method: req.method().clone(),
        url: req.url().to_string(),
        headers: req.headers().clone(),
        body: req
            .body()
            .and_then(nanocode_http::Body::request_body)
            .unwrap_or_default(),
    };
    layer
        .send(req, layer::Next::new(&ClientSender { client }))
        .await
        .map(HttpResponse::from_layer)
        .map_err(HttpError::from)
}

#[cfg(not(target_family = "wasm"))]
async fn send_client(
    client: &HttpClient,
    request: nanocode_http::Request,
) -> Result<layer::Response, layer::Error> {
    use nanocode_sync::TryStreamExt;
    let again = request.try_clone();
    let mut response = match (client.execute(request).await, again) {
        (Err(error), Some(again)) if nanocode_tls::peer_discarded_record(&error) => {
            nanocode_trace::warn!(
                target: "nanocode_claude",
                %error,
                "the peer could not read a record of a Claude Messages request; sending the request again"
            );
            nanocode_trace::Span::current().record("request.resent", true);
            client.execute(again).await
        }
        (sent, _) => sent,
    }
    .map(nanocode_http::decode_response)
    .map_err(|e| layer::Error::from(client_error(e)))?;
    let status = response.status();
    let headers = std::mem::take(response.headers_mut());
    Ok(layer::Response::new(
        status,
        headers,
        Box::pin(
            response
                .bytes_stream()
                .map_ok(Vec::from)
                .map_err(|e| layer::Error::from(client_error(e))),
        ),
    ))
}

#[cfg(not(target_family = "wasm"))]
struct ClientSender<'a> {
    client: &'a HttpClient,
}

#[cfg(not(target_family = "wasm"))]
impl layer::Sender for ClientSender<'_> {
    fn send(
        &self,
        req: layer::Request,
    ) -> layer::BoxFuture<'_, Result<layer::Response, layer::Error>> {
        Box::pin(async move {
            let req = self
                .client
                .request(req.method, req.url)
                .headers(req.headers)
                .body(req.body)
                .build()
                .map_err(|e| layer::Error::from(client_error(e)))?;
            send_client(self.client, req).await
        })
    }
}

#[cfg(not(target_family = "wasm"))]
fn gzip_padded(body: &[u8]) -> Result<Vec<u8>, HttpError> {
    let mut rnd = [0_u8; 2 + GZIP_PADDING_LENGTHS];
    nanocode_platform::fill_random(&mut rnd).map_err(|e| encode_error(&e))?;
    let len = usize::from(u16::from_le_bytes([rnd[0], rnd[1]])) % GZIP_PADDING_LENGTHS;
    let mut out = Vec::with_capacity(body.len() + 1 + len);
    out.extend_from_slice(body);
    out.push(b' ');
    out.extend(
        rnd[2..2 + len]
            .iter()
            .map(|b| if b & 1 == 0 { b' ' } else { b'\t' }),
    );
    Ok(out)
}

#[cfg(not(target_family = "wasm"))]
fn encode_error(e: &dyn std::error::Error) -> HttpError {
    HttpError::Transport {
        retryable: false,
        timeout: false,
        unsent: true,
        detail: format!("gzip request body: {e}"),
    }
}

#[cfg(not(target_family = "wasm"))]
fn client_error(e: nanocode_http::Error) -> HttpError {
    let mut detail = e.to_string();
    let mut src = std::error::Error::source(&e);
    while let Some(cause) = src {
        detail.push_str(": ");
        detail.push_str(&cause.to_string());
        src = cause.source();
    }
    HttpError::Transport {
        retryable: nanocode_http::retryable(&e),
        timeout: e.is_timeout(),
        unsent: e.is_connect() || e.is_builder() || nanocode_tls::peer_discarded_record(&e),
        detail,
    }
}

#[cfg(not(target_family = "wasm"))]
pub(crate) async fn preconnect(client: &HttpClient, endpoint: &str) -> Result<(), HttpError> {
    client.preconnect(endpoint).await.map_err(client_error)
}

#[cfg(target_family = "wasm")]
#[expect(
    clippy::unused_async,
    reason = "a WebAssembly host opens its own connections"
)]
pub(crate) async fn preconnect(_client: &HttpClient, _endpoint: &str) -> Result<(), HttpError> {
    Ok(())
}

#[cfg(target_family = "wasm")]
pub(crate) async fn post(
    client: &HttpClient,
    endpoint: &str,
    headers: HeaderMap,
    body: layer::RequestBody,
    gzip: bool,
    anthropic_version: bool,
    layer: Option<&dyn Layer>,
) -> Result<HttpResponse, HttpError> {
    assert!(!gzip);
    post_with(
        client.0.as_ref(),
        endpoint,
        headers,
        body,
        anthropic_version,
        layer,
    )
    .await
}

pub(crate) async fn post_with(
    transport: &dyn HttpTransport,
    endpoint: &str,
    mut headers: HeaderMap,
    body: layer::RequestBody,
    anthropic_version: bool,
    layer: Option<&dyn Layer>,
) -> Result<HttpResponse, HttpError> {
    default_headers(&mut headers, anthropic_version);
    let req = layer::Request {
        method: Method::POST,
        url: endpoint.to_owned(),
        headers,
        body,
    };
    let Some(layer) = layer else {
        return post_idle(transport, req).await;
    };
    layer
        .send(req, layer::Next::new(&TransportSender { transport }))
        .await
        .map(HttpResponse::from_layer)
        .map_err(HttpError::from)
}

async fn post_idle(
    transport: &dyn HttpTransport,
    request: layer::Request,
) -> Result<HttpResponse, HttpError> {
    nanocode_platform::timeout(crate::MESSAGES_HEAD_TIMEOUT, transport.send(request))
        .await
        .map_err(|_| host::stalled(crate::MESSAGES_HEAD_TIMEOUT))?
        .map(|r| r.idle(crate::MESSAGES_STREAM_IDLE_TIMEOUT))
}

struct TransportSender<'a> {
    transport: &'a dyn HttpTransport,
}

impl layer::Sender for TransportSender<'_> {
    fn send(
        &self,
        req: layer::Request,
    ) -> layer::BoxFuture<'_, Result<layer::Response, layer::Error>> {
        Box::pin(async move {
            post_idle(self.transport, req)
                .await
                .map(HttpResponse::into_layer)
                .map_err(layer::Error::from)
        })
    }
}
