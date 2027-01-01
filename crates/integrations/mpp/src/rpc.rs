use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
    time::Duration,
};

use nanocode_http::{Url, header};
use serde_json::{Value, json};

const MAX_RATE_LIMIT_RETRIES: u32 = 20;
const INITIAL_BACKOFF: Duration = Duration::from_millis(10);
const MAX_BACKOFF_HINT: Duration = Duration::from_secs(5 * 60);
const RATE_LIMIT_CODES: [i64; 4] = [429, -32005, -32055, 1008];
const RATE_LIMIT_MESSAGES: [&str; 6] = [
    "rate limit",
    "rate exceeded",
    "too many requests",
    "credits limited",
    "request limit",
    "maximum number of concurrent requests",
];

#[derive(Debug, Clone)]
pub(crate) enum RpcFault {
    Http {
        status: u16,
        body: String,
        retry_after: Option<Duration>,
    },
    Response {
        code: i64,
        message: String,
        data: Option<Value>,
    },
    Transport(String),
    Decode(String),
    NullResponse,
    MaxRetries(String),
}

impl fmt::Display for RpcFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http { status, body, .. } if body.is_empty() => {
                write!(f, "HTTP error {status} with empty body")
            }
            Self::Http { status, body, .. } => write!(f, "HTTP error {status} with body: {body}"),
            Self::Response {
                code,
                message,
                data,
            } => {
                write!(
                    f,
                    "server returned an error response: error code {code}: {message}"
                )?;
                if let Some(d) = data {
                    write!(f, ", data: {d}")?;
                }
                Ok(())
            }
            Self::Transport(e) => f.write_str(e),
            Self::Decode(e) => write!(f, "deserialization error: {e}"),
            Self::NullResponse => {
                f.write_str("server returned a null response when a non-null response was expected")
            }
            Self::MaxRetries(e) => write!(f, "Max retries exceeded {e}"),
        }
    }
}

impl std::error::Error for RpcFault {}

impl RpcFault {
    pub(crate) fn message(&self) -> Option<&str> {
        match self {
            Self::Response { message, .. } => Some(message),
            _ => None,
        }
    }

    pub(crate) const fn code(&self) -> Option<i64> {
        match self {
            Self::Response { code, .. } => Some(*code),
            _ => None,
        }
    }

    pub(crate) const fn data(&self) -> Option<&Value> {
        match self {
            Self::Response { data, .. } => data.as_ref(),
            _ => None,
        }
    }

    fn retryable(&self) -> bool {
        match self {
            Self::Http {
                status,
                retry_after: Some(_),
                ..
            } => *status >= 400,
            Self::Http { status, .. } => matches!(*status, 429 | 503),
            Self::Response {
                code, message: m, ..
            } => {
                RATE_LIMIT_CODES.contains(code)
                    || (*code == -32012 && m.contains("credits"))
                    || matches!(
                        m.as_str(),
                        "header not found" | "daily request count exceeded, request rate limited"
                    )
                    || RATE_LIMIT_MESSAGES.iter().any(|s| m.contains(s))
            }
            Self::Transport(e) => e.contains("429 Too Many Requests"),
            Self::NullResponse => true,
            Self::Decode(_) | Self::MaxRetries(_) => false,
        }
    }

    fn backoff_hint(&self) -> Option<Duration> {
        let hint = match self {
            Self::Http { retry_after, .. } => *retry_after,
            Self::Response { message, data, .. } => data
                .as_ref()
                .map(|d| &d["rate"]["backoff_seconds"])
                .and_then(|s| {
                    s.as_u64().map(Duration::from_secs).or_else(|| {
                        s.as_f64()
                            .map(|f| Duration::from_secs((f as u64).saturating_add(1)))
                    })
                })
                .or_else(|| {
                    let after = message.split_once("try again in ")?.1.trim_start();
                    let (digits, rest) =
                        after.split_at(after.bytes().take_while(u8::is_ascii_digit).count());
                    let n: u64 = digits.parse().ok()?;
                    match rest
                        .trim()
                        .trim_end_matches(|c: char| c.is_ascii_punctuation())
                    {
                        "ms" => Some(Duration::from_millis(n)),
                        "s" => Some(Duration::from_secs(n)),
                        _ => None,
                    }
                }),
            _ => None,
        };
        hint.map(|h| h.min(MAX_BACKOFF_HINT))
    }
}

#[derive(Clone)]
pub(crate) struct Rpc {
    client: nanocode_http::Client,
    url: Url,
    queued: Arc<AtomicU32>,
    ids: Arc<AtomicU64>,
}

struct Queued(Arc<AtomicU32>);

impl Drop for Queued {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Rpc {
    pub(crate) fn new(client: Option<&nanocode_http::Client>, url: Url) -> Self {
        Self {
            client: client.cloned().unwrap_or_else(nanocode_http::client),
            url,
            queued: Arc::default(),
            ids: Arc::default(),
        }
    }

    async fn once(&self, body: &[u8]) -> Result<Value, RpcFault> {
        let tx_err = |e: nanocode_http::Error| RpcFault::Transport(e.to_string());
        let resp = self
            .client
            .post(self.url.clone())
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.to_vec())
            .send()
            .await
            .map(nanocode_http::decode_flate_response)
            .map_err(tx_err)?;
        let status = resp.status();
        let retry_after = resp
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        let text = resp.text().await.map_err(tx_err)?;
        if !status.is_success() {
            return Err(RpcFault::Http {
                status: status.as_u16(),
                body: text,
                retry_after,
            });
        }
        let ans: Value =
            serde_json::from_str(&text).map_err(|e| RpcFault::Decode(e.to_string()))?;
        if let Some(err) = ans.get("error") {
            return Err(RpcFault::Response {
                code: err["code"].as_i64().unwrap_or_default(),
                message: err["message"].as_str().unwrap_or_default().to_owned(),
                data: err.get("data").filter(|d| !d.is_null()).cloned(),
            });
        }
        ans.get("result")
            .cloned()
            .ok_or_else(|| RpcFault::Decode(format!("no result in {text}")))
    }

    async fn request(&self, method: &str, params: Option<Value>) -> Result<Value, RpcFault> {
        let id = self.ids.fetch_add(1, Ordering::Relaxed);
        let mut payload = json!({ "method": method, "id": id, "jsonrpc": "2.0" });
        if let Some(p) = params {
            payload["params"] = p;
        }
        let body = serde_json::to_vec(&payload).map_err(|e| RpcFault::Decode(e.to_string()))?;
        let ahead = u64::from(self.queued.fetch_add(1, Ordering::SeqCst));
        let _guard = Queued(self.queued.clone());
        let mut retries = 0;
        loop {
            let err = match self.once(&body).await {
                Ok(v) => return Ok(v),
                Err(e) if e.retryable() => e,
                Err(e) => return Err(e),
            };
            retries += 1;
            if retries > MAX_RATE_LIMIT_RETRIES {
                return Err(RpcFault::MaxRetries(err.to_string()));
            }
            let cur = u64::from(self.queued.load(Ordering::SeqCst));
            let budget = if cur > 50 { cur.min(ahead) / 50 } else { 0 };
            let wait = err.backoff_hint().unwrap_or(INITIAL_BACKOFF);
            nanocode_platform::sleep(wait.saturating_add(Duration::from_secs(budget))).await;
        }
    }

    pub(crate) async fn call(&self, method: &str, params: Value) -> Result<Value, RpcFault> {
        self.request(method, Some(params)).await
    }

    pub(crate) async fn call_without_params(&self, method: &str) -> Result<Value, RpcFault> {
        self.request(method, None).await
    }

    pub(crate) async fn call_as<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
    ) -> Result<T, RpcFault> {
        let res = self.call(method, params).await?;
        if res.is_null() {
            return Err(RpcFault::NullResponse);
        }
        serde_json::from_value(res).map_err(|e| RpcFault::Decode(e.to_string()))
    }
}
