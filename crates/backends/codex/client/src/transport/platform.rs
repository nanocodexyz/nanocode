use std::{future::Future, pin::Pin};

use crate::client::{
    ModelConfig, OpenAiAuthSnapshot, ResponsesError,
    http::ResponsesHttp,
    socket::{ConnectionMetadata, ResponsesSocket},
    tower::{ResponsesServiceError, ResponsesServiceResponse},
};

#[cfg(target_family = "wasm")]
pub(crate) type ServiceFuture =
    Pin<Box<dyn Future<Output = Result<ResponsesServiceResponse, ResponsesServiceError>>>>;

#[cfg(not(target_family = "wasm"))]
pub(crate) type ServiceFuture =
    Pin<Box<dyn Future<Output = Result<ResponsesServiceResponse, ResponsesServiceError>> + Send>>;

#[derive(Clone)]
pub(crate) struct ServicePlatform {
    #[cfg(target_family = "wasm")]
    host: Option<std::sync::Arc<dyn super::host::HostTransport>>,
    http: ResponsesHttp,
}

impl ServicePlatform {
    pub(crate) const fn http(&self) -> &ResponsesHttp {
        &self.http
    }

    #[cfg(target_family = "wasm")]
    pub(crate) fn new(config: &ModelConfig) -> Self {
        Self {
            host: config.host_transport.clone(),
            http: ResponsesHttp::new(
                config.host_transport.clone(),
                config.chat_gateway.clone(),
                config.responses_gateway.clone(),
                config.prompt_cache_retention,
            ),
        }
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn with_http_client(config: &ModelConfig, client: nanocode_http::Client) -> Self {
        Self {
            http: ResponsesHttp::new(
                client,
                config.host_transport.clone(),
                config.chat_gateway.clone(),
                config.responses_gateway.clone(),
                config.http_layer.clone(),
                config.prompt_cache_retention,
            ),
        }
    }
}

pub(crate) async fn connect_socket(
    platform: &ServicePlatform,
    config: &ModelConfig,
    auth: &OpenAiAuthSnapshot,
    session_id: &str,
    thread_id: &str,
    turn_state: Option<&str>,
) -> Result<(ResponsesSocket, ConnectionMetadata), ResponsesError> {
    #[cfg(target_family = "wasm")]
    {
        let host = platform
            .host
            .as_deref()
            .ok_or(ResponsesError::HostUnavailable)?;
        ResponsesSocket::connect(
            host,
            &config.websocket_url,
            auth,
            session_id,
            thread_id,
            turn_state,
            config.model.uses_responses_lite(),
        )
        .await
    }
    #[cfg(not(target_family = "wasm"))]
    {
        let _ = platform;
        ResponsesSocket::connect(
            &config.websocket_url,
            auth,
            session_id,
            thread_id,
            turn_state,
            config.model.uses_responses_lite(),
        )
        .await
    }
}
