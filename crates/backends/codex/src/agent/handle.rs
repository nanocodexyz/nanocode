use super::*;
use nanocode_agent_core::backend::{BackendFuture, created, created_batch};

pub(super) struct OpenAiAgentFactory {
    pub(super) commands: mpsc::WeakSender<Command>,
    pub(super) shutdown: DriverShutdown,
    pub(super) conversation_id: Arc<str>,
}

impl OpenAiAgentFactory {
    fn snapshot(&self) -> BackendFuture<Result<ChildState>> {
        let commands = self.commands.upgrade();
        let shutdown = self.shutdown.clone();
        Box::pin(async move {
            let commands = commands.ok_or(NanocodeError::AgentStopped)?;
            request_command(&commands, &shutdown, |result| Command::ChildSnapshot {
                result,
            })
            .await
        })
    }
}

impl super::backend::AgentFactory for OpenAiAgentFactory {
    fn ensure_available(&self, _parent: AgentHandle) -> BackendFuture<Result<()>> {
        let available = self.shutdown.is_running()
            && self
                .commands
                .upgrade()
                .is_some_and(|commands| !commands.is_closed());
        Box::pin(async move {
            if available {
                Ok(())
            } else {
                Err(NanocodeError::AgentStopped)
            }
        })
    }

    fn spawn(
        &self,
        _parent: AgentHandle,
        options: SpawnOptions,
        host_context: Option<Arc<str>>,
    ) -> BackendFuture<Result<(Agent, AgentEvents)>> {
        let commands = self.commands.upgrade();
        let shutdown = self.shutdown.clone();
        Box::pin(async move {
            options.validate_harness()?;
            if options
                .selected_family()
                .is_some_and(|family| family != crate::HarnessFamily::Codex)
            {
                return Err(NanocodeError::InvalidRequest(
                    "Claude harness requires a configured child factory".into(),
                ));
            }
            let commands = commands.ok_or(NanocodeError::AgentStopped)?;
            let spawned = request_command(&commands, &shutdown, |result| Command::Spawn {
                restore: None,
                options,
                host_context,
                result,
            })
            .await;
            created(spawned).await
        })
    }

    fn spawn_many(
        &self,
        _parent: AgentHandle,
        count: usize,
        observer: Arc<dyn Fn(&str) + Send + Sync>,
        host_context: Option<Arc<str>>,
    ) -> BackendFuture<Result<Vec<(Agent, AgentEvents)>>> {
        let commands = self.commands.upgrade();
        let shutdown = self.shutdown.clone();
        Box::pin(async move {
            let commands = commands.ok_or(NanocodeError::AgentStopped)?;
            let spawned = request_command(&commands, &shutdown, |result| Command::SpawnBatch {
                count,
                observer: Some(observer),
                host_context,
                result,
            })
            .await;
            created_batch(spawned).await
        })
    }

    fn settings(
        &self,
        _parent: AgentHandle,
    ) -> BackendFuture<Result<(crate::ModelSelection, Thinking)>> {
        let snapshot = self.snapshot();
        Box::pin(async move {
            let s = snapshot.await?;
            Ok((crate::ModelSelection::Codex(s.model), s.thinking))
        })
    }

    fn reasoning_mode(&self, _parent: AgentHandle) -> BackendFuture<Result<ReasoningMode>> {
        let snapshot = self.snapshot();
        Box::pin(async move { Ok(snapshot.await?.reasoning_mode) })
    }

    fn restore(
        &self,
        _parent: AgentHandle,
        checkpoint: SessionCheckpoint,
        host_context: Option<Arc<str>>,
    ) -> BackendFuture<Result<(Agent, AgentEvents)>> {
        let commands = self.commands.upgrade();
        let shutdown = self.shutdown.clone();
        Box::pin(async move {
            let snapshot = ChildState::from_checkpoint(checkpoint)?;
            let commands = commands.ok_or(NanocodeError::AgentStopped)?;
            let restored = request_command(&commands, &shutdown, |result| Command::Spawn {
                options: SpawnOptions::new()
                    .model(snapshot.model)
                    .thinking(snapshot.thinking)
                    .reasoning_mode(snapshot.reasoning_mode),
                restore: Some(Box::new(snapshot)),
                host_context,
                result,
            })
            .await;
            created(restored).await
        })
    }

    fn fork(
        &self,
        _parent: AgentHandle,
        request: ForkRequest,
    ) -> BackendFuture<Result<(Agent, AgentEvents)>> {
        let commands = self.commands.upgrade();
        let shutdown = self.shutdown.clone();
        let conversation_id = Arc::clone(&self.conversation_id);
        Box::pin(async move {
            let commands = commands.ok_or(NanocodeError::AgentStopped)?;
            let session_id = super::backend::fork_session_id(&request)?;
            let (point, origin) = request.into_parts();
            let point = super::backend::resolve_fork_point(point, &conversation_id)?;
            created(request_fork(&commands, &shutdown, point, origin, session_id, None).await).await
        })
    }
}

pub(super) async fn request_fork(
    commands: &mpsc::Sender<Command>,
    shutdown: &DriverShutdown,
    point: ForkFrom,
    origin: crate::Origin,
    session_id: SessionId,
    policy: Option<Arc<dyn execution::ExecutionPolicy>>,
) -> Result<(Agent, AgentEvents)> {
    if !matches!(
        origin,
        crate::Origin::Fork | crate::Origin::SideConversation
    ) {
        return Err(NanocodeError::InvalidRequest(
            "a fork must be a fork or a side conversation".into(),
        ));
    }
    request_command(commands, shutdown, |result| Command::Fork {
        origin,
        point,
        session_id,
        policy,
        result,
    })
    .await
}

pub(super) async fn request_command<T>(
    commands: &mpsc::Sender<Command>,
    shutdown: &DriverShutdown,
    command: impl FnOnce(oneshot::Sender<Result<T>>) -> Command,
) -> Result<T> {
    let (result, receiver) = oneshot::channel();
    if commands.send(command(result)).await.is_err() {
        return Err(shutdown.stopped_error().await);
    }
    match receiver.await {
        Ok(Err(NanocodeError::AgentStopped)) | Err(_) => Err(shutdown.stopped_error().await),
        Ok(outcome) => outcome,
    }
}
