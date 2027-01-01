use super::handle::request_fork;
use super::turn::{ControlAction, OperationKind, PromptCommand};
use super::*;
pub use nanocode_agent_core::backend::AgentFactory;
pub use nanocode_agent_core::backend::*;

pub(super) fn resolve_fork_point(
    point: crate::session::ForkPoint,
    conversation_id: &str,
) -> Result<ForkFrom> {
    match point {
        crate::session::ForkPoint::Latest => Ok(ForkFrom::Latest),
        crate::session::ForkPoint::Turn(completed) => {
            let boundary = completed
                .boundary()
                .ok_or(NanocodeError::ReplayedCheckpointUnavailable)?;
            let Some(committed) = boundary.downcast::<CommittedSession>() else {
                if !boundary.is::<super::checkpoint::ReplayedBoundary>()
                    && let Ok(checkpoint) = boundary.checkpoint()
                {
                    checkpoint.require_family(crate::HarnessFamily::Codex)?;
                }
                return Err(NanocodeError::ReplayedCheckpointUnavailable);
            };
            if committed.lineage_id() != conversation_id {
                return Err(NanocodeError::CheckpointLineageMismatch);
            }
            Ok(ForkFrom::Live(committed))
        }
        crate::session::ForkPoint::Checkpoint(checkpoint) => {
            checkpoint.require_family(crate::HarnessFamily::Codex)?;
            if checkpoint.conversation_id() != conversation_id {
                return Err(NanocodeError::CheckpointLineageMismatch);
            }
            let conversation = ChildState::from_checkpoint(checkpoint)?
                .conversation
                .ok_or(NanocodeError::ForkBeforeCompletedTurn)?;
            Ok(ForkFrom::Snapshot(Box::new(conversation)))
        }
        _ => Err(NanocodeError::ReplayedCheckpointUnavailable),
    }
}

pub(super) fn fork_session_id(request: &ForkRequest) -> Result<SessionId> {
    request.requested_session_id().map_or_else(
        || Ok(SessionId::new()),
        |id| {
            id.parse::<SessionId>().map_err(|error| {
                NanocodeError::InvalidRequest(format!("fork session id {id}: {error}"))
            })
        },
    )
}

pub(super) struct LocalLifecycle {
    pub(super) child_handle: AgentHandle,
    pub(super) commands: mpsc::Sender<Command>,
    pub(super) execution: Execution,
    pub(super) shutdown: DriverShutdown,
    pub(super) checkpoints: Arc<CheckpointSource>,
    pub(super) initial_ready: Arc<nanocode_sync::Slot<oneshot::Receiver<Result<()>>>>,
    pub(super) images: ImageHistory,
    pub(super) ending_turn: Arc<nanocode_sync::Atom<Option<u64>>>,
}

async fn store_prompt_images(images: &ImageHistory, prompt: &mut Prompt) -> Result<()> {
    images
        .store_prompt(&mut prompt.instruction)
        .await
        .map_err(nanocode_durability::agent_store_error)
}

fn current_span() -> Option<nanocode_trace::Span> {
    let parent = nanocode_trace::Span::current();
    (!parent.is_disabled()).then_some(parent)
}

const CODEX_CAPABILITIES: Capabilities = {
    let mut capabilities = Capabilities::NONE;
    capabilities.checkpoint = true;
    capabilities.resume = true;
    capabilities.fork = true;
    capabilities.fork_at = true;
    capabilities.side_conversation = true;
    capabilities.side_question = true;
    capabilities.spawn = true;
    capabilities.steering = true;
    capabilities.identified_steering = true;
    capabilities.compaction = true;
    capabilities.developer_messages = true;
    capabilities.context = true;
    capabilities.thinking = crate::session::Mutability::Anytime;
    capabilities.service_tier = crate::session::Mutability::Anytime;
    capabilities.ultrafast_service_tier = true;
    capabilities
};

impl LocalLifecycle {
    fn request<T: AgentSend + 'static>(
        &self,
        build: impl FnOnce(oneshot::Sender<Result<T>>) -> Command + AgentSend + 'static,
    ) -> BackendFuture<Result<T>> {
        let commands = self.commands.clone();
        let shutdown = self.shutdown.clone();
        Box::pin(async move { request_command(&commands, &shutdown, build).await })
    }

    fn control(&self, action: ControlAction) -> BackendFuture<Result<()>> {
        self.request(move |result| Command::Control { action, result })
    }

    fn snapshot(&self) -> BackendFuture<Result<ChildState>> {
        self.request(|result| Command::ChildSnapshot { result })
    }

    fn steer_cmd(
        &self,
        key: BackendTurnKey,
        id: Option<String>,
        mut prompt: Prompt,
    ) -> BackendFuture<Result<()>> {
        let commands = self.commands.clone();
        let shutdown = self.shutdown.clone();
        let images = self.images.clone();
        Box::pin(async move {
            store_prompt_images(&images, &mut prompt).await?;
            request_command(&commands, &shutdown, |result| Command::Control {
                action: ControlAction::Steer {
                    key: TurnKey(key.0),
                    id,
                    prompt,
                },
                result,
            })
            .await
        })
    }
}

impl LifecycleBackend for LocalLifecycle {
    fn harness_family(&self) -> crate::HarnessFamily {
        crate::HarnessFamily::Codex
    }

    fn capabilities(&self) -> Capabilities {
        let mut capabilities = CODEX_CAPABILITIES;
        let model = self
            .child_handle
            .harness_model()
            .capabilities(crate::ModelTransport::Native);
        capabilities.ultrafast_service_tier = model.supports_service_tier(ServiceTier::Ultrafast);
        if !model.fast_mode() {
            capabilities.service_tier = crate::session::Mutability::Fixed;
        }
        capabilities
    }

    fn persistence(&self) -> Option<Persistence> {
        self.execution
            .policy()
            .and_then(|p| p.durable_state_id())
            .map(Persistence::durable)
    }

    fn submit(&self, mut request: BackendPrompt) -> BackendFuture<Result<BackendTurn>> {
        let commands = self.commands.clone();
        let execution = self.execution.clone();
        let shutdown = self.shutdown.clone();
        let images = self.images.clone();
        Box::pin(async move {
            store_prompt_images(&images, &mut request.prompt).await?;
            if !request.carried_steers.is_empty()
                && !execution
                    .policy()
                    .is_some_and(|p| p.supports_steer_receipts())
            {
                return Err(NanocodeError::UnsupportedCapability {
                    capability: "carried_steers",
                });
            }
            for (_, prompt) in &mut request.carried_steers {
                store_prompt_images(&images, prompt).await?;
            }
            let execution_operation = request
                .request_id
                .map(|id| ExecutionOperation::new(OperationKind::Caller, id))
                .or_else(|| {
                    execution.policy().is_some().then(|| {
                        ExecutionOperation::new(
                            OperationKind::Automatic,
                            SessionId::new().to_string(),
                        )
                    })
                });
            let (result, receiver) = oneshot::channel();
            let (accepted, acceptance) = execution_operation
                .as_ref()
                .map(|_| oneshot::channel())
                .unzip();
            let turn = Box::new(PromptCommand {
                key: TurnKey(request.key.0),
                prompt: request.prompt,
                carried_steers: request.carried_steers,
                execution_operation,
                cancel_on_admission: request.cancel_on_admission,
                thinking: None,
                service_tier: None,
                parent: current_span(),
                events: EventSink::from_publisher(request.events),
                result,
            });
            if commands
                .send(Command::Prompt { turn, accepted })
                .await
                .is_err()
            {
                return Err(shutdown.stopped_error().await);
            }
            let request_id = if let Some(acceptance) = acceptance {
                Some(match acceptance.await {
                    Ok(Ok(request_id)) => request_id,
                    Ok(Err(NanocodeError::AgentStopped)) | Err(_) => {
                        return Err(shutdown.stopped_error().await);
                    }
                    Ok(Err(error)) => return Err(error),
                })
            } else {
                None
            };
            Ok(BackendTurn {
                request_id,
                result: Box::pin(
                    async move { receiver.await.map_err(|_| NanocodeError::TurnStopped)? },
                ),
            })
        })
    }

    fn route(&self, mut request: BackendPrompt) -> BackendFuture<Result<BackendPromptRoute>> {
        let commands = self.commands.clone();
        let shutdown = self.shutdown.clone();
        let execution = self.execution.clone();
        let images = self.images.clone();
        Box::pin(async move {
            store_prompt_images(&images, &mut request.prompt).await?;
            if let Some(id) = &request.request_id
                && execution
                    .identified_steer_accepted(id.clone(), &request.prompt)
                    .await?
            {
                return Ok(BackendPromptRoute::Steered);
            }
            let begun = request.begun.clone();
            let (turn_result, turn_receiver) = oneshot::channel();
            let (route_result, route_receiver) = oneshot::channel();
            let turn = Box::new(PromptCommand {
                key: TurnKey(request.key.0),
                prompt: request.prompt,
                carried_steers: Vec::new(),
                execution_operation: None,
                cancel_on_admission: request.cancel_on_admission,
                thinking: None,
                service_tier: None,
                parent: current_span(),
                events: EventSink::from_publisher(request.events),
                result: turn_result,
            });
            if commands
                .send(Command::RoutePrompt {
                    turn,
                    request_id: request.request_id,
                    route_result,
                })
                .await
                .is_err()
            {
                return Err(shutdown.stopped_error().await);
            }
            match route_receiver.await {
                Ok(Ok(PromptRouteKind::Started { request_id })) => {
                    if let Some(begun) = begun {
                        begun().await?;
                    }
                    Ok(BackendPromptRoute::Started(BackendTurn {
                        request_id,
                        result: Box::pin(async move {
                            turn_receiver
                                .await
                                .map_err(|_| NanocodeError::TurnStopped)?
                        }),
                    }))
                }
                Ok(Ok(PromptRouteKind::Steered)) => Ok(BackendPromptRoute::Steered),
                Ok(Err(NanocodeError::AgentStopped)) | Err(_) => {
                    Err(shutdown.stopped_error().await)
                }
                Ok(Err(error)) => Err(error),
            }
        })
    }

    fn steer(&self, key: BackendTurnKey, prompt: Prompt) -> BackendFuture<Result<()>> {
        self.steer_cmd(key, None, prompt)
    }

    fn steer_with_id(
        &self,
        key: BackendTurnKey,
        id: String,
        prompt: Prompt,
    ) -> BackendFuture<Result<()>> {
        self.steer_cmd(key, Some(id), prompt)
    }

    fn unfinished_request(&self, id: String) -> BackendFuture<Result<bool>> {
        let execution = self.execution.clone();
        Box::pin(async move { execution.unfinished_operation(id).await })
    }

    fn steer_receipt(
        &self,
        id: String,
        mut prompt: Prompt,
    ) -> BackendFuture<Result<SteerReceiptStatus>> {
        let execution = self.execution.clone();
        let images = self.images.clone();
        Box::pin(async move {
            store_prompt_images(&images, &mut prompt).await?;
            execution.steer_receipt(id, &prompt).await
        })
    }

    fn withdraw_steer(&self, key: BackendTurnKey, id: String) -> BackendFuture<Result<bool>> {
        self.request(move |result| Command::WithdrawSteer {
            key: TurnKey(key.0),
            id,
            result,
        })
    }

    fn cancel(&self, key: BackendTurnKey) -> BackendFuture<Result<()>> {
        self.control(ControlAction::Cancel(TurnKey(key.0)))
    }

    fn end_after_tools(&self, key: BackendTurnKey) -> BackendFuture<Result<()>> {
        self.ending_turn.set(Some(key.0));
        Box::pin(async { Ok(()) })
    }

    fn cancel_active(&self) -> BackendFuture<Result<()>> {
        self.control(ControlAction::CancelActive)
    }

    fn set_harness_model(&self, model: crate::ModelSelection) -> BackendFuture<Result<()>> {
        let Some(model) = model.as_codex() else {
            return Box::pin(async {
                Err(NanocodeError::InvalidRequest(
                    "model belongs to another harness family".into(),
                ))
            });
        };
        self.control(ControlAction::SetModel(model))
    }

    fn set_thinking(&self, thinking: Thinking) -> BackendFuture<Result<()>> {
        self.control(ControlAction::SetThinking(thinking))
    }

    fn set_auto_compact_token_limit(&self, limit: Option<u64>) -> BackendFuture<Result<()>> {
        self.control(ControlAction::SetAutoCompactTokenLimit(limit))
    }

    fn set_compaction_thinking(&self, thinking: Option<Thinking>) -> BackendFuture<Result<()>> {
        self.control(ControlAction::SetCompactionThinking(thinking))
    }

    fn set_fast_mode(&self, enabled: bool) -> BackendFuture<Result<()>> {
        self.set_service_tier(ServiceTier::from_fast_mode(enabled))
    }

    fn set_service_tier(&self, service_tier: ServiceTier) -> BackendFuture<Result<()>> {
        self.control(ControlAction::SetServiceTier(service_tier))
    }

    fn preconnect(&self) -> BackendFuture<Result<()>> {
        self.control(ControlAction::Preconnect)
    }

    fn compact(&self) -> BackendFuture<Result<()>> {
        self.control(ControlAction::Compact {
            parent: current_span(),
            instructions: None,
        })
    }

    fn compact_with(&self, instructions: String) -> BackendFuture<Result<()>> {
        self.control(ControlAction::Compact {
            parent: current_span(),
            instructions: Some(instructions),
        })
    }

    fn append_developer_message(&self, text: String) -> BackendFuture<Result<AgentSessionContext>> {
        self.request(move |result| Command::AppendDeveloperMessage {
            text,
            result: super::turn::DeveloperMessageResult::Context(result),
        })
    }

    fn append_developer_notice(
        &self,
        text: String,
        prefix: Option<String>,
    ) -> BackendFuture<Result<bool>> {
        self.request(move |result| Command::AppendDeveloperMessage {
            text,
            result: super::turn::DeveloperMessageResult::Notice { prefix, result },
        })
    }

    fn context(&self) -> BackendFuture<Result<AgentSessionContext>> {
        self.request(|result| Command::Context { result })
    }

    fn transcript(&self) -> BackendFuture<Result<Vec<crate::input::PromptMessage>>> {
        let snapshot = self.snapshot();
        Box::pin(async move {
            Ok(snapshot
                .await?
                .conversation
                .as_ref()
                .map(SessionSnapshot::transcript)
                .unwrap_or_default())
        })
    }

    fn generate_title_with_model(
        &self,
        content: String,
        model: crate::ModelSelection,
    ) -> BackendFuture<Result<Option<String>>> {
        let thinking = model.default_thinking();
        self.generate_title_with_thinking(content, model, thinking)
    }

    fn generate_title_with_thinking(
        &self,
        content: String,
        model: crate::ModelSelection,
        thinking: crate::Thinking,
    ) -> BackendFuture<Result<Option<String>>> {
        let Some(model) = model.as_codex() else {
            let name = model.as_str().to_owned();
            return Box::pin(async move {
                Err(NanocodeError::InvalidRequest(format!(
                    "the Codex harness cannot title a session with {name}"
                )))
            });
        };
        self.request(move |result| Command::GenerateTitle {
            content,
            model,
            thinking,
            result,
        })
    }

    fn side_question(
        &self,
        question: String,
    ) -> BackendFuture<Result<nanocode_agent_core::SideAnswer>> {
        self.request(move |result| Command::SideQuestion { question, result })
    }

    fn checkpoint(&self) -> BackendFuture<Result<SessionCheckpoint>> {
        let snapshot = self.snapshot();
        Box::pin(async move { snapshot.await?.into_checkpoint() })
    }

    fn settings(&self) -> BackendFuture<Result<(crate::ModelSelection, Thinking, ReasoningMode)>> {
        let snapshot = self.snapshot();
        Box::pin(async move {
            let state = snapshot.await?;
            Ok((
                crate::ModelSelection::Codex(state.model),
                state.thinking,
                state.reasoning_mode,
            ))
        })
    }

    fn persist_initial(&self) -> BackendFuture<Result<()>> {
        let ready = self.initial_ready.take();
        Box::pin(async move {
            match ready {
                Some(ready) => ready.await.map_err(|_| NanocodeError::AgentStopped)?,
                None => Ok(()),
            }
        })
    }

    fn discard_initial(&self) -> BackendFuture<Result<()>> {
        let execution = self.execution.clone();
        Box::pin(async move {
            if let Some(policy) = execution.policy() {
                policy.discard_initial_checkpoint().await?;
            }
            Ok(())
        })
    }

    fn spawn(&self, options: SpawnOptions) -> BackendFuture<Result<(Agent, AgentEvents)>> {
        let parent = self.child_handle.clone();
        Box::pin(async move { parent.spawn_with(options).await })
    }

    fn fork(&self, request: ForkRequest) -> BackendFuture<Result<(Agent, AgentEvents)>> {
        let commands = self.commands.clone();
        let shutdown = self.shutdown.clone();
        let checkpoints = Arc::clone(&self.checkpoints);
        let execution = self.execution.clone();
        Box::pin(async move {
            let session_id = fork_session_id(&request)?;
            let (point, origin) = request.into_parts();
            let point = resolve_fork_point(point, checkpoints.conversation_id())?;
            let policy = execution.branch_policy(&checkpoints.child_info(&session_id, origin))?;
            request_fork(&commands, &shutdown, point, origin, session_id, policy).await
        })
    }

    fn flush(&self) -> BackendFuture<Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn shutdown(&self) -> BackendFuture<Result<()>> {
        let commands = self.commands.clone();
        let execution = self.execution.clone();
        let shutdown = self.shutdown.clone();
        Box::pin(async move {
            if shutdown.request() && commands.send(Command::Shutdown).await.is_err() {
                let outcome = execution
                    .shutdown()
                    .await
                    .and(Err(NanocodeError::AgentStopped));
                shutdown.complete(outcome);
            }
            shutdown.outcome().await.map_err(NanocodeError::Shutdown)
        })
    }
}
