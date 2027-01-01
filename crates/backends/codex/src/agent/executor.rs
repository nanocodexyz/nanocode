use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use crate::Result;
use crate::agent::execution::ExecutionFuture;
use crate::client::{
    __private::ModelConfig,
    ResponseError,
    tower::{ResponsesAttempt, ResponsesClient, ResponsesServiceResponse, Service},
};

#[cfg(not(target_family = "wasm"))]
pub(super) type ServiceFactory = Arc<dyn Fn(Arc<ModelConfig>) -> ResponsesClientBox + Send + Sync>;

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(super) type ServiceFactory = Arc<dyn Fn(Arc<ModelConfig>) -> ResponsesClientBox>;

#[cfg(not(target_family = "wasm"))]
pub(crate) trait AgentSend: Send {}

#[cfg(not(target_family = "wasm"))]
impl<T: Send> AgentSend for T {}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(crate) trait AgentSend {}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
impl<T> AgentSend for T {}

#[cfg(not(target_family = "wasm"))]
pub(crate) trait AgentFactory: Send + Sync {}

#[cfg(not(target_family = "wasm"))]
impl<T: Send + Sync> AgentFactory for T {}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(crate) trait AgentFactory {}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
impl<T> AgentFactory for T {}

#[cfg(not(target_family = "wasm"))]
pub(super) fn spawn_driver(driver: ExecutionFuture<'static, ()>) -> Result<()> {
    let runtime = nanocode_platform::Handle::try_current()
        .map_err(|_| crate::NanocodeError::TokioRuntimeUnavailable)?;
    runtime.spawn(driver);
    Ok(())
}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(super) fn spawn_driver(driver: ExecutionFuture<'static, ()>) -> Result<()> {
    nanocode_platform::spawn_local(driver);
    Ok(())
}

pub(crate) type ResponsesClientBox = Box<dyn ResponsesExecutor>;

pub(crate) trait ResponsesExecutor: AgentSend {
    fn execute(
        &mut self,
        request: ResponsesAttempt,
    ) -> ExecutionFuture<'_, std::result::Result<ResponsesServiceResponse, ResponseError>>;

    fn preconnect(&mut self, request: ResponsesAttempt) -> Option<ExecutionFuture<'static, ()>>;
}

impl<S> ResponsesExecutor for ResponsesClient<S>
where
    S: Service<ResponsesAttempt, Response = ResponsesServiceResponse> + AgentSend + 'static,
    S::Error: Into<ResponseError> + AgentSend + 'static,
    S::Future: AgentSend + 'static,
{
    fn execute(
        &mut self,
        request: ResponsesAttempt,
    ) -> ExecutionFuture<'_, std::result::Result<ResponsesServiceResponse, ResponseError>> {
        Box::pin(async move { Self::execute(self, request).await.map_err(Into::into) })
    }

    fn preconnect(&mut self, request: ResponsesAttempt) -> Option<ExecutionFuture<'static, ()>> {
        let service = self.service_mut();
        if !matches!(
            service.poll_ready(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Ok(()))
        ) {
            return None;
        }
        let connected = service.call(request);
        Some(Box::pin(async move { drop(connected.await) }))
    }
}
