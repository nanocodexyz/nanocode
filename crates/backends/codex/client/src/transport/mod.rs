pub mod anthropic;
pub(crate) mod chat;
#[cfg(not(target_family = "wasm"))]
pub(crate) mod connector;
#[cfg(not(target_family = "wasm"))]
pub use connector::connect_async;
#[cfg(not(target_family = "wasm"))]
pub(crate) mod deflate;
pub(crate) mod endpoint;
pub(crate) mod error;
pub(crate) mod freeform;
pub(crate) mod gateway;
pub mod host;
#[cfg(target_family = "wasm")]
pub(crate) use host::socket;
pub(crate) mod http;
pub(crate) mod platform;
#[cfg(not(target_family = "wasm"))]
pub(crate) mod socket;
pub(crate) mod telemetry;
mod wire;

pub(crate) use wire::OutgoingRequest;

use std::{fmt, str::FromStr};

pub use crate::client::tower::attempt::{
    TransportStats, TransportStatsDelta, TransportStatsSnapshot,
};
#[doc(hidden)]
pub use chat::translate_for_sim;
pub use chat::{
    ChatGateway, DEFAULT_STALL_TIMEOUT, OPENCODE_GO_API_BASE_URL, OPENCODE_SESSION,
    OPENROUTER_API_BASE_URL,
};
pub use endpoint::{ApiFormat, EndpointError, models_endpoint};
pub(crate) use error::RetryReceipt;
pub use error::{ResponsesError, RetryAdvice, RetryAfter};
pub use gateway::{GatewayHeader, ResponsesGateway};
pub use nanocode_http::layer;
#[cfg(not(target_family = "wasm"))]
pub use nanocode_tls::install_default_rustls_crypto_provider;
#[cfg(not(target_family = "wasm"))]
#[doc(hidden)]
pub use socket::socket_headers_for_sim;
pub use telemetry::TRANSPORT;
pub use wire::EncodedRequest;

pub(crate) mod idle {
    use std::{future::Future, time::Duration};

    pub(crate) const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
    pub(crate) const STALLED: &str = "the stream stalled";

    #[derive(Default)]
    pub(crate) struct IdleTimer(Option<nanocode_platform::Sleep>);

    impl IdleTimer {
        pub(crate) async fn within<T>(
            &mut self,
            timeout: Duration,
            read: impl Future<Output = T>,
        ) -> Option<T> {
            let deadline = nanocode_platform::now() + timeout;
            let sleep = self
                .0
                .get_or_insert_with(|| nanocode_platform::Sleep::until(deadline));
            let mut read = std::pin::pin!(read);
            loop {
                nanocode_sync::select! {
                    value = &mut read => return Some(value),
                    () = &mut *sleep => {
                        if nanocode_platform::now() >= deadline {
                            self.0 = None;
                            return None;
                        }
                        sleep.reset(deadline);
                    }
                }
            }
        }
    }
}

pub(crate) enum SendOutcome {
    Sent,
    Disconnected,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ResponsesTransport {
    #[default]
    WebSocket,
    Https,
}

impl ResponsesTransport {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WebSocket => "responses_websocket_v2",
            Self::Https => "responses_https_sse",
        }
    }
}

impl fmt::Display for ResponsesTransport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::WebSocket => "websocket",
            Self::Https => "https",
        })
    }
}

impl FromStr for ResponsesTransport {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "websocket" | "ws" => Ok(Self::WebSocket),
            "https" | "http" => Ok(Self::Https),
            _ => Err(format!(
                "invalid Responses transport {value:?}; expected websocket or https"
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ResponsesHistory {
    #[default]
    Incremental,
    FullReplay,
}

impl fmt::Display for ResponsesHistory {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Incremental => "incremental",
            Self::FullReplay => "full-replay",
        })
    }
}

impl FromStr for ResponsesHistory {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "incremental" => Ok(Self::Incremental),
            "full-replay" | "replay" => Ok(Self::FullReplay),
            _ => Err(format!(
                "invalid Responses history policy {value:?}; expected incremental or full-replay"
            )),
        }
    }
}
