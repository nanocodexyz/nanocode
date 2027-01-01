mod branch;
mod control;
mod telemetry;

use super::execution::{
    ExecutionAdmission, ExecutionFuture, ExecutionTurn, SteerDelivery, SteerQueue, SteerReceipt,
    SteerSender,
};
use super::spawn::{validate_model_reasoning_mode, validate_model_thinking};
use super::turn::{ControlAction, DeveloperMessageResult, OperationKind, PromptCommand};
use super::*;
use crate::ErrorExt as _;
pub(super) use branch::{AgentOrigin, BranchSpawner, PromptCacheKeyMode};
pub(super) use control::DriverShutdown;
use control::{
    TurnDefaults, begin_shutdown, cancel_queued_turn, handle_idle_command, model_change_locked,
    queue_turn, queued_execution_operation,
};
use nanocode_agent_config::configuration::run_failure;
use telemetry::{
    ReasoningSettings, agent_compact_span, agent_turn_span, emit_replayed_terminal,
    record_compact_span, record_prompt_content,
};

type PendingCompact = (
    Option<nanocode_trace::Span>,
    Option<String>,
    oneshot::Sender<Result<()>>,
);

pub(super) struct AgentDriver {
    commands: mpsc::Receiver<Command>,
    events: EventSink,
    transport_stats: Arc<TransportStats>,
    tools: Tools,
    workspace: Option<Arc<str>>,
    spawner: BranchSpawner,
    origin: AgentOrigin,
    checkpoints: Arc<CheckpointSource>,
    execution: Execution,
    ending_turn: Arc<nanocode_sync::Atom<Option<u64>>>,
    session_id: String,
    thread_model: Model,
    default_thinking: Thinking,
    default_service_tier: ServiceTier,
    prompt_cache: ModelPromptCache,
    turn_index: u64,
    logical_seed: Option<(u64, Option<String>)>,
    logical_turn_index: u64,
    latest_fork_checkpoint: Option<Arc<CommittedSession>>,
    queued_turns: VecDeque<QueuedTurn>,
    pending_compact: Option<PendingCompact>,
    pending_developer_messages: Vec<(String, DeveloperMessageResult)>,
    developer_checkpoint_ready: bool,
    intake: Intake,
    shutdown_failures: Vec<String>,
}

struct ActiveTurn<'a> {
    key: TurnKey,
    input_events: &'a EventSink,
    steers: &'a SteerSender,
    steer_preempt: &'a watch::Sender<u64>,
    accepted_steers: &'a mut Vec<(Option<String>, SteerReceipt)>,
    steer_ids: &'a mut std::collections::HashMap<String, (String, bool)>,
    execution_turn: &'a ExecutionTurn,
    model_call_index: &'a std::sync::atomic::AtomicU32,
    cancel: &'a mut Option<oneshot::Sender<CancelKind>>,
    cancel_result: &'a mut Option<oneshot::Sender<Result<()>>>,
    fork_snapshot_rx: &'a mut watch::Receiver<Option<ModelCheckpoint>>,
}

enum BusyAction {
    Continue,
    Break,
    PreemptCompact,
    Reopen,
}

impl AgentDriver {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        commands: mpsc::Receiver<Command>,
        events: EventSink,
        transport_stats: Arc<TransportStats>,
        tools: Tools,
        workspace: Option<Arc<str>>,
        spawner: BranchSpawner,
        origin: AgentOrigin,
        checkpoints: Arc<CheckpointSource>,
        execution: Execution,
        ending_turn: Arc<nanocode_sync::Atom<Option<u64>>>,
    ) -> Self {
        let session_id = events.request_id().to_owned();
        let thread_model = spawner.config.model;
        let default_thinking = spawner.config.thinking;
        let default_service_tier = spawner.config.service_tier;
        let prompt_cache = ModelPromptCache::new(
            spawner.prompt_cache_key.clone(),
            Arc::clone(&spawner.lineage_id),
            spawner.shared_prompt_cache.clone(),
        );
        let logical_seed = execution.policy().and_then(|p| p.logical_turn());
        let logical_turn_index = logical_seed.as_ref().map_or(0, |(turn, _)| *turn);
        Self {
            commands,
            events,
            transport_stats,
            tools,
            workspace,
            spawner,
            origin,
            checkpoints,
            execution,
            ending_turn,
            session_id,
            thread_model,
            default_thinking,
            default_service_tier,
            prompt_cache,
            turn_index: 0,
            logical_seed,
            logical_turn_index,
            latest_fork_checkpoint: None,
            queued_turns: VecDeque::new(),
            pending_compact: None,
            pending_developer_messages: Vec::new(),
            developer_checkpoint_ready: true,
            intake: Intake::Open,
            shutdown_failures: Vec::new(),
        }
    }

    pub(super) async fn run(
        mut self: Box<Self>,
        client: ResponsesClientBox,
        initial_model: Option<PreparedCheckpoint>,
        initial_persisted: oneshot::Sender<Result<()>>,
    ) -> Result<()> {
        if let Some(initial) = &initial_model {
            self.latest_fork_checkpoint = Some(Arc::new(
                CommittedSession::new(
                    Arc::clone(&self.spawner.lineage_id),
                    self.thread_model,
                    self.default_thinking,
                    self.default_service_tier,
                    self.spawner.config.reasoning_mode,
                    initial.checkpoint.clone(),
                )
                .with_retained_snapshot(self.spawner.restored_snapshot.take()),
            ));
        }
        let mut model = Box::new(self.build_model(client, initial_model));
        if let Some(connect) = model.preconnect() {
            super::executor::spawn_driver(connect)?;
        }
        let mut initial_notices = Ok(());
        for text in std::mem::take(&mut self.spawner.codex.initial_developer_messages) {
            match model.append_developer_message(text, None, self.workspace.as_deref()) {
                Ok(snapshot) => self.latest_fork_checkpoint = Some(self.committed(snapshot)),
                Err(error) => {
                    initial_notices = Err(error);
                    break;
                }
            }
        }
        let child = matches!(
            self.origin.start,
            crate::session::SessionStart::Restore
                | crate::session::SessionStart::New(
                    crate::Origin::Subagent | crate::Origin::Fork | crate::Origin::SideConversation
                )
        );
        let outcome = if let Err(error) = initial_notices {
            Err(error)
        } else if let Some(policy) = self.execution.policy()
            && (child || policy.commits_initial())
        {
            policy
                .commit_initial_checkpoint(
                    self.latest_fork_checkpoint
                        .as_deref()
                        .map(CommittedSession::snapshot),
                    crate::execution::InitialSettings {
                        model: self.thread_model,
                        thinking: self.default_thinking,
                        service_tier: self.default_service_tier,
                    },
                )
                .await
        } else {
            Ok(())
        };
        drop(initial_persisted.send(outcome));
        self.event_loop(&mut model).await
    }

    fn defaults(&self) -> TurnDefaults {
        TurnDefaults {
            model: self.thread_model,
            thinking: self.default_thinking,
            service_tier: self.default_service_tier,
        }
    }

    fn committed(&self, snapshot: ModelCheckpoint) -> Arc<CommittedSession> {
        Arc::new(CommittedSession::new(
            Arc::clone(&self.spawner.lineage_id),
            self.thread_model,
            self.default_thinking,
            self.default_service_tier,
            self.spawner.config.reasoning_mode,
            snapshot,
        ))
    }

    fn build_model(
        &self,
        client: ResponsesClientBox,
        prepared: Option<PreparedCheckpoint>,
    ) -> ModelRun {
        let mut model = if let Some(prepared) = prepared {
            ModelRun::from_checkpoint(
                self.events.clone(),
                Arc::clone(&self.spawner.config),
                client,
                Arc::clone(&self.transport_stats),
                self.tools.clone(),
                self.prompt_cache.clone(),
                prepared,
                self.spawner.codex.host_context.clone(),
            )
        } else {
            ModelRun::new(
                self.events.clone(),
                Arc::clone(&self.spawner.provider_session_id),
                Arc::clone(&self.spawner.config),
                client,
                Arc::clone(&self.transport_stats),
                self.tools.clone(),
                self.prompt_cache.clone(),
                self.spawner.context_source.clone(),
                self.spawner.codex.host_context.clone(),
            )
        };
        model.set_before_compaction(self.spawner.codex.before_compaction.clone());
        model.set_after_compaction(self.spawner.codex.after_compaction.clone());
        model.set_before_tool_call(self.spawner.codex.before_tool_call.clone());
        model.set_deadline(
            self.spawner.codex.deadline,
            self.spawner.lineage.parent_session_id.is_none(),
        );
        model.set_persistence_nudge(self.spawner.codex.persistence_nudge.clone());
        model.set_images(self.spawner.codex.images.clone());
        model
    }

    fn reset_model(&self, model: &mut ModelRun) {
        let client = (self.spawner.service_factory)(Arc::clone(&self.spawner.config));
        let prepared = self.latest_fork_checkpoint.as_deref().map(|checkpoint| {
            prepare_checkpoint(
                checkpoint.model().clone(),
                &self.spawner.config,
                &self.tools,
                self.spawner.context_source.clone(),
            )
        });
        *model = self.build_model(client, prepared);
    }

    fn session_context(
        &self,
        checkpoint: Option<&CommittedSession>,
    ) -> Result<AgentSessionContext> {
        agent_session_context(
            checkpoint,
            self.workspace.as_deref(),
            &self.spawner.context_source,
        )
    }

    async fn begin_shutdown(&mut self) {
        begin_shutdown(
            &mut self.commands,
            &mut self.queued_turns,
            self.default_thinking,
            self.default_service_tier,
        )
        .await;
        self.intake.close();
    }

    fn dispatch_idle(
        &self,
        command: Command,
        checkpoint: Option<&Arc<CommittedSession>>,
        use_latest_request: bool,
    ) {
        let defaults = if use_latest_request {
            self.defaults().latest_request(&self.prompt_cache)
        } else {
            self.defaults()
        };
        handle_idle_command(
            command,
            checkpoint,
            &self.spawner,
            defaults,
            &self.session_id,
            self.workspace.clone(),
            &self.execution,
        );
    }

    fn enqueue_prompt(&mut self, mut turn: PromptCommand) {
        turn.thinking = Some(self.default_thinking);
        turn.service_tier = Some(self.default_service_tier);
        self.queued_turns.push_back(queue_turn(
            turn,
            self.default_thinking,
            self.default_service_tier,
        ));
    }

    fn handle_setting(
        &mut self,
        model: Option<&mut ModelRun>,
        action: ControlAction,
        result: oneshot::Sender<Result<()>>,
    ) -> Option<(ControlAction, oneshot::Sender<Result<()>>)> {
        let outcome = match action {
            ControlAction::SetModel(requested) => {
                if model.is_some() && requested == self.thread_model {
                    Ok(())
                } else {
                    Err(model_change_locked())
                }
            }
            ControlAction::SetThinking(thinking) => {
                validate_model_thinking(self.thread_model, thinking)
                    .map(|()| self.default_thinking = thinking)
            }
            ControlAction::SetAutoCompactTokenLimit(limit) => {
                Arc::make_mut(&mut self.spawner.config).auto_compact_token_limit = limit;
                Ok(())
            }
            ControlAction::SetCompactionThinking(thinking) => {
                set_compaction_thinking(&mut self.spawner.config, self.thread_model, thinking)
            }
            ControlAction::SetServiceTier(service_tier) => {
                crate::ModelSelection::Codex(self.thread_model)
                    .capabilities(crate::ModelTransport::Native)
                    .check_service_tier(service_tier)
                    .map(|()| self.default_service_tier = service_tier)
            }
            ControlAction::Preconnect => match model {
                Some(model) => model
                    .preconnect()
                    .map_or(Ok(()), super::executor::spawn_driver),
                None => Ok(()),
            },
            other => return Some((other, result)),
        };
        drop(result.send(outcome));
        None
    }

    async fn cancel_queued(&mut self, target: TurnKey) -> Result<()> {
        let Some((operation, prompt)) = queued_execution_operation(&self.queued_turns, target)
        else {
            return Err(NanocodeError::TurnNotCancellable);
        };
        let recovered = operation
            .as_ref()
            .is_some_and(ExecutionOperation::is_recovered);
        let (persisted, committed) = match operation.as_ref() {
            Some(op) if !recovered => (
                Box::pin(self.execution.cancel_operation(op.id(), &prompt)).await,
                true,
            ),
            Some(op) => (
                Ok(()),
                match self.execution.policy() {
                    Some(policy) => policy.cancel(op.id().to_owned(), None).await.is_ok(),
                    None => false,
                },
            ),
            None => (Ok(()), false),
        };
        persisted.and_then(|()| {
            if settle_cancelled_queued_turn(
                &mut self.queued_turns,
                target,
                recovered,
                committed,
                &self.spawner.config,
            ) {
                Ok(())
            } else {
                Err(NanocodeError::TurnNotCancellable)
            }
        })
    }

    async fn deliver_developer_message(
        &mut self,
        model: &mut ModelRun,
        text: String,
        result: DeveloperMessageResult,
    ) -> bool {
        if result
            .prefix()
            .is_some_and(|prefix| model.developer_notice_current(prefix, &text))
        {
            result.skip();
            return false;
        }
        let committed = match model.append_developer_message(
            text,
            result.prefix(),
            self.workspace.as_deref(),
        ) {
            Ok(snapshot) => {
                let checkpoint = self.committed(snapshot);
                let res = match self.execution.policy() {
                    Some(policy) => policy.commit_checkpoint(checkpoint.snapshot()).await,
                    None => Ok(()),
                };
                match res {
                    Ok(()) => {
                        self.latest_fork_checkpoint = Some(checkpoint);
                        Ok(())
                    }
                    Err(error) => {
                        self.reset_model(model);
                        Err(error)
                    }
                }
            }
            Err(error) => Err(error),
        };
        complete_developer_message(result, committed, || {
            self.session_context(self.latest_fork_checkpoint.as_deref())
        })
    }

    async fn drain_developer_messages(&mut self, model: &mut ModelRun) {
        let mut pending = std::mem::take(&mut self.pending_developer_messages).into_iter();
        while let Some((text, result)) = pending.next() {
            if self.deliver_developer_message(model, text, result).await {
                self.begin_shutdown().await;
                for (_, remaining) in pending {
                    remaining.fail(NanocodeError::AgentStopped);
                }
                break;
            }
        }
    }

    async fn run_cancelled_queued(
        &mut self,
        model: &mut ModelRun,
        turn: PromptCommand,
        cancellation_committed: bool,
    ) {
        let thinking = turn.thinking.unwrap_or(self.default_thinking);
        let service_tier = turn.service_tier.unwrap_or(self.default_service_tier);
        self.turn_index += 1;
        let turn_span = agent_turn_span(
            turn.parent.as_ref(),
            &self.session_id,
            &self.spawner.lineage_id,
            &self.origin,
            ReasoningSettings {
                model: self.thread_model,
                mode: self.spawner.config.reasoning_mode,
                effort: thinking,
            },
            self.turn_index,
            turn.prompt.text_bytes(),
        );
        drop(turn.parent);
        turn_span.record("status", "cancelled");
        turn_span.record("otel.status_code", "ERROR");
        record_prompt_content(&turn_span, &turn.prompt);
        let _guard = turn_span.enter();
        let persisted = if cancellation_committed {
            Ok(())
        } else if let Some(op) = &turn.execution_operation {
            Box::pin(self.execution.cancel_operation(op.id(), &turn.prompt)).await
        } else {
            Ok(())
        };
        self.developer_checkpoint_ready &= persisted.is_ok();
        model.set_events(turn.events);
        let outcome = match persisted {
            Ok(()) => model
                .emit_cancelled_before_start(
                    &turn.prompt,
                    self.workspace.as_deref(),
                    thinking,
                    service_tier,
                    &NanocodeError::TurnCancelled,
                )
                .and(Err(NanocodeError::TurnCancelled)),
            Err(error) => model
                .emit_failed_before_start(
                    &turn.prompt,
                    self.workspace.as_deref(),
                    thinking,
                    service_tier,
                    &error,
                )
                .and(Err(error)),
        };
        model.set_events(self.events.clone());
        let outcome = self
            .execution
            .recover_failure(
                turn.execution_operation
                    .as_ref()
                    .map(ExecutionOperation::id),
                outcome,
            )
            .await;
        if !self.intake.is_open()
            && let Err(error) = &outcome
            && !matches!(error, NanocodeError::TurnCancelled)
        {
            self.shutdown_failures.push(error.to_string());
        }
        if self.intake.is_open() && outcome_requires_reopen(&outcome) {
            self.begin_shutdown().await;
        }
        drop(_guard);
        drop(turn.result.send(outcome));
    }

    async fn resolve_admission(
        &self,
        admission: Result<(String, ExecutionAdmission)>,
        caller: bool,
        reply: AdmissionReply,
        mut turn: PromptCommand,
        reopen: &mut bool,
    ) -> Option<PromptCommand> {
        let replay_thinking = turn.thinking.unwrap_or(self.default_thinking);
        let replay_tier = turn
            .service_tier
            .unwrap_or(self.spawner.config.service_tier);
        match admission {
            Ok((
                operation_id,
                kind @ (ExecutionAdmission::Execute | ExecutionAdmission::Resume),
            )) => {
                if let Err(error) = Execution::accepted_input(
                    &turn.events,
                    &turn.prompt,
                    "prompt",
                    Some(&operation_id),
                ) {
                    self.execution.release_claim(&operation_id).await;
                    reply.send_err(error);
                    return None;
                }
                let _ = reply.send_ok(operation_id.clone());
                turn.execution_operation = Some(if matches!(kind, ExecutionAdmission::Resume) {
                    ExecutionOperation::new(OperationKind::Recovered, operation_id)
                } else {
                    ExecutionOperation::admitted(operation_id, caller)
                });
                Some(turn)
            }
            Ok((operation_id, ExecutionAdmission::Completed { output, snapshot })) => {
                if !reply.send_ok(operation_id.clone()) {
                    return None;
                }
                if let Err(error) = emit_replayed_terminal(
                    &turn.events,
                    &self.spawner.config,
                    replay_thinking,
                    "completed",
                    &output.usage,
                ) {
                    drop(turn.result.send(Err(error)));
                    return None;
                }
                let boundary = match snapshot {
                    Some(snapshot) => Some(self.checkpoints.replayed(
                        snapshot,
                        self.spawner.config.model,
                        replay_thinking,
                        replay_tier,
                    )),
                    None => self.latest_fork_checkpoint.as_ref().map(|committed| {
                        self.checkpoints
                            .live(Arc::clone(committed), replay_thinking, replay_tier)
                    }),
                };
                drop(turn.result.send(Ok(TurnResult {
                    request_id: Some(operation_id),
                    turn_id: None,
                    final_message: output.final_message,
                    usage: Some(output.usage),
                    boundary,
                })));
                None
            }
            Ok((operation_id, ExecutionAdmission::Failed { error, .. })) => {
                if !reply.send_ok(operation_id) {
                    return None;
                }
                let outcome = emit_replayed_terminal(
                    &turn.events,
                    &self.spawner.config,
                    replay_thinking,
                    "failed",
                    &TurnUsage::default(),
                )
                .and(Err(NanocodeError::ReplayedExecutionFailed(error)));
                drop(turn.result.send(outcome));
                None
            }
            Ok((operation_id, ExecutionAdmission::Cancelled)) => {
                if !reply.send_ok(operation_id) {
                    return None;
                }
                let outcome = emit_replayed_terminal(
                    &turn.events,
                    &self.spawner.config,
                    replay_thinking,
                    "cancelled",
                    &TurnUsage::default(),
                )
                .and(Err(NanocodeError::TurnCancelled));
                drop(turn.result.send(outcome));
                None
            }
            Err(error) => {
                *reopen = is_reopen(&error);
                reply.send_err(error);
                None
            }
        }
    }

    async fn accept_command(&self, command: Command, reopen: &mut bool) -> Option<Command> {
        let Command::Prompt { mut turn, accepted } = command else {
            return Some(command);
        };
        if turn.execution_operation.is_none() {
            if let Err(error) =
                Execution::accepted_input(&turn.events, &turn.prompt, "prompt", None)
            {
                drop(turn.result.send(Err(error)));
                return None;
            }
            return Some(Command::Prompt { turn, accepted });
        }
        let Some(accepted) = accepted else {
            return Some(Command::Prompt {
                turn,
                accepted: None,
            });
        };
        let operation = turn.execution_operation.take().unwrap();
        let caller = operation.is_caller();
        let admission = match operation.kind {
            OperationKind::Caller => self
                .execution
                .admit(&operation.id, &turn.prompt)
                .await
                .map(|admission| (operation.id, admission)),
            OperationKind::Automatic => {
                self.execution
                    .admit_automatic(operation.id, &turn.prompt)
                    .await
            }
            OperationKind::Admitted | OperationKind::AdmittedCaller => {
                Ok((operation.id, ExecutionAdmission::Execute))
            }
            OperationKind::Recovered => Ok((operation.id, ExecutionAdmission::Resume)),
        };
        self.resolve_admission(
            admission,
            caller,
            AdmissionReply::Prompt(accepted),
            *turn,
            reopen,
        )
        .await
        .map(|turn| Command::Prompt {
            turn: Box::new(turn),
            accepted: None,
        })
    }

    async fn accept_route(
        &self,
        turn: PromptCommand,
        request_id: Option<String>,
        route_result: oneshot::Sender<Result<PromptRouteKind>>,
        reopen: &mut bool,
    ) -> Option<PromptCommand> {
        if let Some(id) = &request_id {
            match self
                .execution
                .identified_steer_accepted(id.clone(), &turn.prompt)
                .await
            {
                Ok(true) => {
                    drop(route_result.send(Ok(PromptRouteKind::Steered)));
                    return None;
                }
                Ok(false) => {}
                Err(error) => {
                    drop(route_result.send(Err(error)));
                    return None;
                }
            }
        }
        if self.execution.policy().is_none() && request_id.is_none() {
            if let Err(error) =
                Execution::accepted_input(&turn.events, &turn.prompt, "prompt", None)
            {
                drop(route_result.send(Err(error)));
                return None;
            }
            drop(route_result.send(Ok(PromptRouteKind::Started { request_id: None })));
            return Some(turn);
        }
        let caller = request_id.is_some();
        let candidate = request_id.unwrap_or_else(|| SessionId::new().to_string());
        let admission = self
            .execution
            .admit_automatic(candidate, &turn.prompt)
            .await;
        self.resolve_admission(
            admission,
            caller,
            AdmissionReply::Route(route_result),
            turn,
            reopen,
        )
        .await
    }

    async fn next_command(&mut self, model: &mut ModelRun) -> Option<Command> {
        loop {
            if let Some(mut queued) = self.queued_turns.pop_front() {
                match queued.state {
                    QueuedState::Pending => {
                        return Some(Command::Prompt {
                            turn: Box::new(queued.turn),
                            accepted: None,
                        });
                    }
                    QueuedState::Cancelled { committed } => {
                        if queued
                            .turn
                            .execution_operation
                            .as_ref()
                            .is_some_and(ExecutionOperation::is_recovered)
                        {
                            queued.turn.cancel_on_admission = true;
                            return Some(Command::Prompt {
                                turn: Box::new(queued.turn),
                                accepted: None,
                            });
                        }
                        Box::pin(self.run_cancelled_queued(model, queued.turn, committed)).await;
                        continue;
                    }
                    QueuedState::Stopped { operation_id } => {
                        self.execution.release_claim(&operation_id).await;
                        let thinking = queued.turn.thinking.unwrap_or(self.default_thinking);
                        let service_tier = queued
                            .turn
                            .service_tier
                            .unwrap_or(self.default_service_tier);
                        model.set_events(queued.turn.events);
                        let emitted = model.emit_cancelled_before_start(
                            &queued.turn.prompt,
                            self.workspace.as_deref(),
                            thinking,
                            service_tier,
                            &NanocodeError::TurnStopped,
                        );
                        model.set_events(self.events.clone());
                        drop(
                            queued
                                .turn
                                .result
                                .send(emitted.and(Err(NanocodeError::TurnStopped))),
                        );
                        continue;
                    }
                }
            }
            if let Some((parent, instructions, result)) = self.pending_compact.take() {
                return Some(Command::Control {
                    action: ControlAction::Compact {
                        parent,
                        instructions,
                    },
                    result,
                });
            }
            if self.developer_checkpoint_ready && !self.pending_developer_messages.is_empty() {
                Box::pin(self.drain_developer_messages(model)).await;
            }
            if !self.intake.is_open() {
                return None;
            }
            let Some(command) = self.commands.recv().await else {
                self.intake.close();
                continue;
            };
            let mut reopen = false;
            let Some(command) = Box::pin(self.accept_command(command, &mut reopen)).await else {
                if reopen {
                    self.begin_shutdown().await;
                }
                continue;
            };
            if matches!(command, Command::Shutdown) {
                self.begin_shutdown().await;
                continue;
            }
            return Some(command);
        }
    }

    async fn event_loop(&mut self, model: &mut ModelRun) -> Result<()> {
        while let Some(command) = self.next_command(model).await {
            let command = if let Command::RoutePrompt {
                turn,
                request_id,
                route_result,
            } = command
            {
                let mut reopen = false;
                let Some(turn) =
                    Box::pin(self.accept_route(*turn, request_id, route_result, &mut reopen)).await
                else {
                    if reopen {
                        self.begin_shutdown().await;
                    }
                    continue;
                };
                Command::Prompt {
                    turn: Box::new(turn),
                    accepted: None,
                }
            } else {
                command
            };
            match command {
                Command::Prompt { turn, .. } => {
                    Box::pin(self.run_turn(model, *turn)).await;
                }
                Command::Control { action, result } => {
                    let Some((action, result)) = self.handle_setting(Some(model), action, result)
                    else {
                        continue;
                    };
                    if let ControlAction::Compact {
                        parent,
                        instructions,
                    } = action
                    {
                        Box::pin(self.run_compact(model, parent, instructions, result)).await;
                    } else {
                        self.dispatch_idle(
                            Command::Control { action, result },
                            self.latest_fork_checkpoint.as_ref(),
                            false,
                        );
                    }
                }
                Command::AppendDeveloperMessage { text, result } => {
                    if !self.pending_developer_messages.is_empty() {
                        self.pending_developer_messages.push((text, result));
                    } else if Box::pin(self.deliver_developer_message(model, text, result)).await {
                        self.begin_shutdown().await;
                    }
                }
                Command::Context { result } => {
                    drop(result.send(self.session_context(self.latest_fork_checkpoint.as_deref())));
                }
                Command::SideQuestion { question, result } => {
                    let checkpoint = match self.latest_fork_checkpoint.clone() {
                        Some(checkpoint) => Ok(checkpoint),
                        None => model
                            .side_checkpoint(self.workspace.as_deref())
                            .map(|snapshot| self.committed(snapshot)),
                    };
                    match checkpoint {
                        Ok(checkpoint) => self.dispatch_idle(
                            Command::SideQuestion { question, result },
                            Some(&checkpoint),
                            true,
                        ),
                        Err(error) => drop(result.send(Err(error))),
                    }
                }
                command => {
                    self.dispatch_idle(command, self.latest_fork_checkpoint.as_ref(), false);
                }
            }
        }
        model.shutdown().await;
        if self.shutdown_failures.is_empty() {
            Ok(())
        } else {
            Err(NanocodeError::InvalidExecutionPolicy(format!(
                "shutdown could not durably settle accepted work: {}",
                self.shutdown_failures.join("; ")
            )))
        }
    }

    async fn poll_busy_command(
        &mut self,
        incoming: Option<Command>,
        mut active: Option<&mut ActiveTurn<'_>>,
    ) -> BusyAction {
        let mut reopen = false;
        let command = match incoming {
            Some(cmd) => match Box::pin(self.accept_command(cmd, &mut reopen)).await {
                Some(cmd) => Some(cmd),
                None if reopen => return BusyAction::Reopen,
                None => return BusyAction::Continue,
            },
            None => None,
        };
        let Some(command) = command else {
            self.intake = Intake::Detached;
            return BusyAction::Break;
        };
        match command {
            Command::Prompt { turn, .. } => {
                self.enqueue_prompt(*turn);
                BusyAction::Continue
            }
            Command::RoutePrompt {
                turn,
                request_id,
                route_result,
            } => {
                if let Some(active) = active.as_deref_mut() {
                    if let Some(id) = &request_id {
                        match self
                            .execution
                            .identified_steer_accepted(id.clone(), &turn.prompt)
                            .await
                        {
                            Ok(true) => {
                                drop(route_result.send(Ok(PromptRouteKind::Steered)));
                                return BusyAction::Continue;
                            }
                            Ok(false) => {}
                            Err(error) => {
                                drop(route_result.send(Err(error)));
                                return BusyAction::Continue;
                            }
                        }
                    }
                    let unfinished = match &request_id {
                        Some(id) => self.execution.unfinished_operation(id.clone()).await,
                        None => Ok(false),
                    };
                    let outcome = match unfinished {
                        Ok(true) => Err(NanocodeError::TurnNotSteerable),
                        Ok(false) => accept_turn_steer(
                            active.input_events,
                            active.steers,
                            active.steer_preempt,
                            active.accepted_steers,
                            request_id.clone(),
                            active.execution_turn,
                            active.model_call_index,
                            turn.prompt.clone(),
                        )
                        .await
                        .map(|()| PromptRouteKind::Steered),
                        Err(error) => Err(error),
                    };
                    if !matches!(outcome, Err(NanocodeError::TurnNotSteerable)) {
                        let reopen = outcome_requires_reopen(&outcome);
                        drop(route_result.send(outcome));
                        return if reopen {
                            BusyAction::Reopen
                        } else {
                            BusyAction::Continue
                        };
                    }
                }
                let mut reopen = false;
                if let Some(routed) =
                    Box::pin(self.accept_route(*turn, request_id, route_result, &mut reopen)).await
                {
                    self.enqueue_prompt(routed);
                }
                if reopen {
                    BusyAction::Reopen
                } else {
                    BusyAction::Continue
                }
            }
            Command::Control { action, result } => {
                let Some((action, result)) = self.handle_setting(None, action, result) else {
                    return BusyAction::Continue;
                };
                match action {
                    ControlAction::Compact {
                        parent,
                        instructions,
                    } => {
                        self.pending_compact = Some((parent, instructions, result));
                        BusyAction::PreemptCompact
                    }
                    ControlAction::Cancel(target) => {
                        if let Some(active) = active.as_deref_mut()
                            && target == active.key
                        {
                            let Some(cancel) = active.cancel.take() else {
                                drop(result.send(Err(NanocodeError::TurnNotCancellable)));
                                return BusyAction::Continue;
                            };
                            let _ = cancel.send(CancelKind::User);
                            *active.cancel_result = Some(result);
                            return BusyAction::Break;
                        }
                        let outcome = self.cancel_queued(target).await;
                        let reopen = outcome_requires_reopen(&outcome);
                        drop(result.send(outcome));
                        if reopen {
                            BusyAction::Reopen
                        } else {
                            BusyAction::Continue
                        }
                    }
                    ControlAction::CancelActive => {
                        if let Some(active) = active.as_deref_mut()
                            && let Some(cancel) = active.cancel.take()
                        {
                            let _ = cancel.send(CancelKind::User);
                            *active.cancel_result = Some(result);
                            return BusyAction::Break;
                        }
                        drop(result.send(Err(NanocodeError::TurnNotCancellable)));
                        BusyAction::Continue
                    }
                    ControlAction::Steer {
                        key: target,
                        id,
                        prompt,
                    } => {
                        let Some(active) = active.as_deref_mut().filter(|a| a.key == target) else {
                            drop(result.send(Err(NanocodeError::TurnNotSteerable)));
                            return BusyAction::Continue;
                        };
                        let supports_receipts = self
                            .execution
                            .policy()
                            .is_some_and(|p| p.supports_steer_receipts());
                        let receipt = if id.is_some() && !supports_receipts {
                            match serde_json::to_string(&prompt) {
                                Ok(receipt) => Some(receipt),
                                Err(error) => {
                                    drop(result.send(Err(NanocodeError::InvalidRequest(
                                        error.to_string(),
                                    ))));
                                    return BusyAction::Continue;
                                }
                            }
                        } else {
                            None
                        };
                        if let (Some(id_ref), Some(input)) = (id.as_ref(), receipt.as_ref())
                            && let Some((known, withdrawn)) = active.steer_ids.get(id_ref)
                        {
                            drop(result.send(if known != input {
                                Err(NanocodeError::InvalidRequest(format!(
                                    "steering message `{id_ref}` already has different input"
                                )))
                            } else if *withdrawn {
                                Err(NanocodeError::InvalidRequest(format!(
                                    "steering message `{id_ref}` was withdrawn"
                                )))
                            } else {
                                Ok(())
                            }));
                            return BusyAction::Continue;
                        }
                        let outcome = accept_turn_steer(
                            active.input_events,
                            active.steers,
                            active.steer_preempt,
                            active.accepted_steers,
                            id.clone(),
                            active.execution_turn,
                            active.model_call_index,
                            prompt,
                        )
                        .await;
                        if let (Some(id), Some(input)) = (id, receipt)
                            && outcome.is_ok()
                        {
                            active.steer_ids.insert(id, (input, false));
                        }
                        let reopen = outcome_requires_reopen(&outcome);
                        drop(result.send(outcome));
                        if reopen {
                            BusyAction::Reopen
                        } else {
                            BusyAction::Continue
                        }
                    }
                    _ => BusyAction::Continue,
                }
            }
            Command::WithdrawSteer {
                key: target,
                id,
                result,
            } => {
                let outcome =
                    if let Some(active) = active.as_deref_mut().filter(|a| a.key == target) {
                        let outcome = match active.accepted_steers.last() {
                            Some((Some(retained_id), steer)) if *retained_id == id => {
                                active.execution_turn.withdraw_steer(steer).await
                            }
                            _ => Ok(false),
                        };
                        if matches!(outcome, Ok(true)) {
                            if let Some((_, withdrawn)) = active.steer_ids.get_mut(&id) {
                                *withdrawn = true;
                            }
                            active.accepted_steers.pop();
                        }
                        outcome
                    } else {
                        Ok(false)
                    };
                let reopen = outcome_requires_reopen(&outcome);
                drop(result.send(outcome));
                if reopen {
                    BusyAction::Reopen
                } else {
                    BusyAction::Continue
                }
            }
            Command::SideQuestion { question, result } => {
                let checkpoint = if let Some(active) = active.as_deref() {
                    self.prompt_cache
                        .live()
                        .or_else(|| active.fork_snapshot_rx.borrow().clone())
                        .map(|snapshot| self.committed(snapshot))
                        .or_else(|| self.latest_fork_checkpoint.clone())
                } else {
                    self.latest_fork_checkpoint.clone()
                };
                self.dispatch_idle(
                    Command::SideQuestion { question, result },
                    checkpoint.as_ref(),
                    true,
                );
                BusyAction::Continue
            }
            cmd @ (Command::ChildSnapshot { .. }
            | Command::Fork { .. }
            | Command::Spawn { .. }
            | Command::SpawnBatch { .. }
            | Command::GenerateTitle { .. }) => {
                if let Some(active) = active.as_deref_mut()
                    && let Some(snapshot) = active.fork_snapshot_rx.borrow_and_update().clone()
                {
                    self.latest_fork_checkpoint = Some(self.committed(snapshot));
                }
                self.dispatch_idle(cmd, self.latest_fork_checkpoint.as_ref(), false);
                BusyAction::Continue
            }
            Command::AppendDeveloperMessage { text, result } => {
                self.pending_developer_messages.push((text, result));
                BusyAction::Continue
            }
            Command::Context { result } => {
                let checkpoint = active
                    .as_deref_mut()
                    .and_then(|a| a.fork_snapshot_rx.borrow_and_update().clone())
                    .map(|snapshot| self.committed(snapshot))
                    .or_else(|| self.latest_fork_checkpoint.clone());
                drop(result.send(self.session_context(checkpoint.as_deref())));
                BusyAction::Continue
            }
            Command::Shutdown => BusyAction::Reopen,
        }
    }

    async fn run_compact(
        &mut self,
        model: &mut ModelRun,
        parent: Option<nanocode_trace::Span>,
        instructions: Option<String>,
        result: oneshot::Sender<Result<()>>,
    ) {
        let span = agent_compact_span(
            parent.as_ref(),
            &self.session_id,
            &self.spawner.lineage_id,
            &self.origin,
        );
        drop(parent);
        let started = nanocode_platform::Instant::now();
        let base_checkpoint = self.latest_fork_checkpoint.clone();
        let admitted = self
            .execution
            .admit_compaction(
                base_checkpoint.as_deref(),
                self.thread_model,
                self.default_thinking,
                self.default_service_tier,
                self.workspace.as_deref(),
                instructions.as_deref(),
            )
            .await;
        let (operation_id, compaction_input, admission) = match admitted {
            Ok(admitted) => admitted,
            Err(error) => {
                let reopen = is_reopen(&error);
                record_compact_span(&span, started, "failed", false);
                drop(result.send(Err(error)));
                if reopen {
                    self.begin_shutdown().await;
                }
                return;
            }
        };
        if !matches!(
            admission,
            ExecutionAdmission::Execute | ExecutionAdmission::Resume
        ) {
            record_compact_span(&span, started, "failed", false);
            drop(
                result.send(Err(NanocodeError::InvalidExecutionPolicy(
                    "standalone compaction identity resolved to an unexpected terminal operation"
                        .to_owned(),
                ))),
            );
            return;
        }
        self.logical_turn_index = self.logical_turn_index.saturating_add(1);
        let execution_turn = self
            .execution
            .start_compaction(operation_id.clone(), compaction_input);
        if let Err(error) = execution_turn.begin(&[]).await {
            if let Some(op_id) = &operation_id {
                self.execution.release_claim(op_id).await;
            }
            let reopen = is_reopen(&error);
            record_compact_span(&span, started, "failed", false);
            drop(result.send(Err(error)));
            if reopen {
                self.begin_shutdown().await;
            }
            return;
        }
        model.set_host_context(
            self.spawner
                .codex
                .host_context
                .clone()
                .or_else(|| operation_id.as_deref().map(Arc::from)),
        );
        let execution_steps = execution_turn.steps();
        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        let mut cancel_tx = Some(cancel_tx);
        model.set_compaction_thinking(self.spawner.config.compaction_thinking);
        model.set_defaults(crate::durability::Settings::new(
            self.default_thinking,
            self.default_service_tier,
            self.spawner.config.reasoning_mode,
        ));
        let mut compact_fut: ExecutionFuture<'_, Result<ModelCompactOutcome>> = Box::pin(
            model
                .compact(
                    self.workspace.clone(),
                    self.default_thinking,
                    self.default_service_tier,
                    self.logical_turn_index,
                    &mut cancel_rx,
                    execution_steps,
                    instructions.as_deref(),
                )
                .instrument(span.clone()),
        );
        let completed = loop {
            if !self.intake.is_open() {
                break compact_fut.as_mut().await;
            }
            nanocode_sync::select! {
                outcome = &mut compact_fut => break outcome,
                command = self.commands.recv() => {
                    match self.poll_busy_command(command, None).await {
                        BusyAction::Continue => {}
                        BusyAction::Break => break compact_fut.as_mut().await,
                        BusyAction::PreemptCompact => {
                            if let Some(cancel) = cancel_tx.take() {
                                let _ = cancel.send(());
                            }
                            break compact_fut.as_mut().await;
                        }
                        BusyAction::Reopen => {
                            if let Some(cancel) = cancel_tx.take() {
                                let _ = cancel.send(());
                            }
                            self.begin_shutdown().await;
                            break compact_fut.as_mut().await;
                        }
                    }
                }
            }
        };
        drop(compact_fut);
        let mut checkpoint_committed = false;
        let outcome = match completed {
            Ok(ModelCompactOutcome::Completed(checkpoint)) => {
                let checkpoint = self.committed(checkpoint);
                let persisted = self
                    .execution
                    .persist(
                        &checkpoint,
                        execution_turn.completed(String::new(), TurnUsage::default()),
                    )
                    .await;
                if persisted.is_ok() {
                    checkpoint_committed = true;
                    self.latest_fork_checkpoint = Some(checkpoint);
                }
                persisted
            }
            Ok(ModelCompactOutcome::Cancelled(checkpoint)) => {
                let checkpoint = self.committed(checkpoint);
                let persisted = Box::pin(
                    self.execution
                        .persist(&checkpoint, execution_turn.interrupted())
                        .instrument(span.clone()),
                )
                .await;
                persisted.and_then(|()| {
                    checkpoint_committed = true;
                    self.latest_fork_checkpoint = Some(checkpoint);
                    model.replace_client((self.spawner.service_factory)(Arc::clone(
                        &self.spawner.config,
                    )));
                    Err(NanocodeError::TurnCancelled)
                })
            }
            Ok(ModelCompactOutcome::Failed { error, checkpoint }) => {
                let checkpoint = self.committed(checkpoint);
                let retryable = is_retry(&error);
                let persisted = Box::pin(
                    self.execution
                        .persist(
                            &checkpoint,
                            execution_turn.failed(error.to_string(), retryable),
                        )
                        .instrument(span.clone()),
                )
                .await;
                persisted.and_then(|()| {
                    if !retryable {
                        checkpoint_committed = true;
                        self.latest_fork_checkpoint = Some(checkpoint);
                    }
                    Err(error)
                })
            }
            Err(error) => Err(error),
        };
        let outcome = self
            .execution
            .recover_failure(operation_id.as_deref(), outcome)
            .await;
        if !checkpoint_committed && outcome.is_err() {
            self.latest_fork_checkpoint = base_checkpoint;
            self.reset_model(model);
        }
        let status = if matches!(&outcome, Err(NanocodeError::TurnCancelled)) {
            "cancelled"
        } else if outcome.is_ok() {
            "completed"
        } else {
            "failed"
        };
        record_compact_span(&span, started, status, outcome.is_ok());
        let reopen_after = outcome_requires_reopen(&outcome);
        self.developer_checkpoint_ready = checkpoint_committed && !reopen_after;
        if !self.developer_checkpoint_ready
            && let Err(error) = &outcome
        {
            let detail = error.to_string();
            for (_, message_result) in self.pending_developer_messages.drain(..) {
                message_result.fail(NanocodeError::InvalidExecutionPolicy(format!(
                    "developer message was not committed because the preceding compaction failed: {detail}"
                )));
            }
        }
        drop(result.send(outcome));
        if self.intake.is_open() && reopen_after {
            self.begin_shutdown().await;
        }
    }

    async fn run_turn(&mut self, model: &mut ModelRun, turn: PromptCommand) {
        let PromptCommand {
            key,
            prompt,
            carried_steers,
            execution_operation,
            cancel_on_admission,
            thinking,
            service_tier,
            parent,
            events,
            result,
        } = turn;
        let recovered_operation = execution_operation
            .as_ref()
            .is_some_and(ExecutionOperation::is_recovered);
        let execution_operation = execution_operation.map(ExecutionOperation::into_id);
        let thinking = thinking.unwrap_or(self.default_thinking);
        let service_tier = service_tier.unwrap_or(self.default_service_tier);
        if let Err(error) = validate_model_thinking(self.thread_model, thinking) {
            if let Some(op_id) = &execution_operation {
                self.execution.release_claim(op_id).await;
            }
            let outcome = self
                .execution
                .recover_failure(execution_operation.as_deref(), Err(error))
                .await;
            drop(result.send(outcome));
            return;
        }
        if cancel_on_admission && !recovered_operation {
            self.queued_turns.push_front(queue_turn(
                PromptCommand {
                    key,
                    prompt,
                    carried_steers,
                    execution_operation: execution_operation
                        .map(|id| ExecutionOperation::admitted(id, false)),
                    cancel_on_admission: true,
                    thinking: Some(thinking),
                    service_tier: Some(service_tier),
                    parent,
                    events,
                    result,
                },
                thinking,
                service_tier,
            ));
            return;
        }
        self.developer_checkpoint_ready = false;
        model.set_host_context(
            self.spawner
                .codex
                .host_context
                .clone()
                .or_else(|| execution_operation.as_deref().map(Arc::from)),
        );
        self.turn_index += 1;
        let continued = recovered_operation
            && self
                .logical_seed
                .as_ref()
                .and_then(|(_, owner)| owner.as_deref())
                .is_some_and(|owner| execution_operation.as_deref() == Some(owner));
        if !continued {
            self.logical_turn_index = self.logical_turn_index.saturating_add(1);
        }
        let turn_span = agent_turn_span(
            parent.as_ref(),
            &self.session_id,
            &self.spawner.lineage_id,
            &self.origin,
            ReasoningSettings {
                model: self.thread_model,
                mode: self.spawner.config.reasoning_mode,
                effort: thinking,
            },
            self.turn_index,
            prompt.text_bytes(),
        );
        drop(parent);
        record_prompt_content(&turn_span, &prompt);
        let execution_turn = self
            .execution
            .start_turn(&prompt, execution_operation.clone());
        let begun = match execution_turn.begin(&carried_steers).await {
            Ok((steers, carried)) => {
                let mut announced = Ok(steers);
                for (id, steer_prompt) in &carried_steers {
                    if carried.contains(id)
                        && let Err(error) =
                            Execution::accepted_input(&events, steer_prompt, "steer", Some(id))
                    {
                        announced = Err(error);
                        break;
                    }
                }
                announced
            }
            Err(error) => Err(error),
        };
        let retained_steers = match begun {
            Ok(steers) => steers,
            Err(error) => {
                if let Some(op_id) = &execution_operation {
                    self.execution.release_claim(op_id).await;
                }
                model.set_events(events);
                let outcome = self
                    .execution
                    .recover_failure(execution_operation.as_deref(), Err(error))
                    .await;
                let emitted = match &outcome {
                    Err(error) => model.emit_failed_before_start(
                        &prompt,
                        self.workspace.as_deref(),
                        thinking,
                        service_tier,
                        error,
                    ),
                    Ok(_) => Ok(()),
                };
                model.set_events(self.events.clone());
                let outcome = emitted.and(outcome);
                let reopen = outcome.as_ref().is_err_and(is_reopen);
                drop(result.send(outcome));
                if reopen {
                    self.begin_shutdown().await;
                }
                return;
            }
        };
        let execution_base_checkpoint = execution_operation
            .as_ref()
            .map(|_| self.latest_fork_checkpoint.clone());
        let execution_steps = execution_turn.steps();
        let (steer_preempt, steer_preempt_rx) = watch::channel(0_u64);
        let steer_rx: SteerQueue = Arc::default();
        let steers = Arc::downgrade(&steer_rx);
        let mut accepted_steers: Vec<_> = retained_steers
            .iter()
            .filter(|steer| steer.model_call_index.is_none())
            .map(|steer| {
                (
                    steer.message_id.clone(),
                    SteerReceipt {
                        durable_index: steer.durable_index,
                        delivery: Arc::clone(&steer.delivery),
                    },
                )
            })
            .collect();
        let mut steer_ids = std::collections::HashMap::<String, (String, bool)>::new();
        let model_call_index = Arc::new(std::sync::atomic::AtomicU32::new(1));
        let (cancel, cancel_rx) = oneshot::channel();
        let (fork_snapshots, mut fork_snapshot_rx) = watch::channel(None);
        let mut fork_snapshots_open = true;
        let mut cancel = Some(cancel);
        if cancel_on_admission && let Some(cancel) = cancel.take() {
            let _ = cancel.send(CancelKind::User);
        }
        let mut cancel_result = None;
        let input_events = events.clone();
        model.set_events(events);
        model.set_compaction_thinking(self.spawner.config.compaction_thinking);
        model.set_defaults(crate::durability::Settings::new(
            self.default_thinking,
            self.default_service_tier,
            self.spawner.config.reasoning_mode,
        ));
        let mut turn_fut: ExecutionFuture<'_, Result<ModelTurnOutcome>> = Box::pin(
            model
                .execute(
                    prompt,
                    self.workspace.clone(),
                    thinking,
                    service_tier,
                    self.logical_turn_index,
                    TurnSteering {
                        preempt: steer_preempt_rx,
                        instant_tool_steering: self.spawner.codex.instant_tool_steering,
                        receiver: steer_rx,
                        retained: retained_steers,
                        model_call_index: Arc::clone(&model_call_index),
                        ending: TurnEnding {
                            requested: Arc::clone(&self.ending_turn),
                            key: key.0,
                        },
                    },
                    cancel_rx,
                    fork_snapshots,
                    execution_steps,
                )
                .instrument(turn_span.clone()),
        );
        let completed = loop {
            if !self.intake.is_open() {
                break turn_fut.as_mut().await;
            }
            nanocode_sync::select! {
                changed = fork_snapshot_rx.changed(), if fork_snapshots_open => {
                    if changed.is_err() {
                        fork_snapshots_open = false;
                        continue;
                    }
                    if let Some(snapshot) = fork_snapshot_rx.borrow_and_update().clone() {
                        self.latest_fork_checkpoint = Some(self.committed(snapshot));
                    }
                }
                outcome = &mut turn_fut => break outcome,
                command = self.commands.recv() => {
                    let mut active = ActiveTurn {
                        key,
                        input_events: &input_events,
                        steers: &steers,
                        steer_preempt: &steer_preempt,
                        accepted_steers: &mut accepted_steers,
                        steer_ids: &mut steer_ids,
                        execution_turn: &execution_turn,
                        model_call_index: &model_call_index,
                        cancel: &mut cancel,
                        cancel_result: &mut cancel_result,
                        fork_snapshot_rx: &mut fork_snapshot_rx,
                    };
                    match self.poll_busy_command(command, Some(&mut active)).await {
                        BusyAction::Continue => {}
                        BusyAction::Break => break turn_fut.as_mut().await,
                        BusyAction::PreemptCompact => {
                            if let Some(cancel) = cancel.take() {
                                let _ = cancel.send(CancelKind::User);
                            }
                            break turn_fut.as_mut().await;
                        }
                        BusyAction::Reopen => {
                            if let Some(cancel) = cancel.take() {
                                let _ = cancel.send(CancelKind::Stop);
                            }
                            self.begin_shutdown().await;
                            break turn_fut.as_mut().await;
                        }
                    }
                }
            }
        };
        drop(turn_fut);
        let mut terminal_failure_committed = false;
        let mut provider_requires_stop = false;
        let (outcome, was_cancelled, cancellation_persisted): (
            Result<TurnResult>,
            bool,
            Option<Result<()>>,
        ) = match completed {
            Ok(ModelTurnOutcome::Completed(CompletedModelTurn {
                final_message,
                usage,
                checkpoint,
            })) => {
                let checkpoint = self.committed(checkpoint);
                let committed = Box::pin(
                    self.execution
                        .persist(
                            &checkpoint,
                            execution_turn.completed(final_message.clone(), usage.clone()),
                        )
                        .instrument(turn_span.clone()),
                )
                .await;
                if committed.is_ok() {
                    terminal_failure_committed = true;
                    self.latest_fork_checkpoint = Some(Arc::clone(&checkpoint));
                }
                (
                    committed.map(|()| TurnResult {
                        request_id: execution_operation.clone(),
                        turn_id: None,
                        final_message,
                        usage: Some(usage),
                        boundary: Some(self.checkpoints.live(checkpoint, thinking, service_tier)),
                    }),
                    false,
                    None,
                )
            }
            Ok(ModelTurnOutcome::Cancelled(_)) if matches!(self.intake, Intake::Closed) => {
                if let Some(op_id) = &execution_operation {
                    self.execution.release_claim(op_id).await;
                }
                model.replace_client((self.spawner.service_factory)(Arc::clone(
                    &self.spawner.config,
                )));
                (Err(NanocodeError::TurnStopped), true, None)
            }
            Ok(ModelTurnOutcome::Cancelled(checkpoint)) => {
                let checkpoint = self.committed(checkpoint);
                let committed = Box::pin(
                    self.execution
                        .persist(&checkpoint, execution_turn.interrupted())
                        .instrument(turn_span.clone()),
                )
                .await;
                if committed.is_ok() {
                    terminal_failure_committed = true;
                    self.latest_fork_checkpoint = Some(Arc::clone(&checkpoint));
                }
                let (persisted, cancellation_persisted) = match committed {
                    Ok(()) => (Ok(()), Ok(())),
                    Err(error) => (Err(duplicate_policy_error(&error)), Err(error)),
                };
                model.replace_client((self.spawner.service_factory)(Arc::clone(
                    &self.spawner.config,
                )));
                (
                    persisted.and(Err(NanocodeError::TurnCancelled)),
                    true,
                    Some(cancellation_persisted),
                )
            }
            Ok(ModelTurnOutcome::Failed { error, checkpoint }) => {
                provider_requires_stop = error_requires_stop(&error);
                let checkpoint = self.committed(checkpoint);
                if is_reopen(&error) {
                    (Err(error), false, None)
                } else {
                    let retryable = matches!(error, NanocodeError::TurnStopped) || is_retry(&error);
                    let committed = Box::pin(
                        self.execution
                            .persist(
                                &checkpoint,
                                execution_turn.failed(error.to_string(), retryable),
                            )
                            .instrument(turn_span.clone()),
                    )
                    .await;
                    if committed.is_ok() && !retryable {
                        self.latest_fork_checkpoint = Some(checkpoint);
                        terminal_failure_committed = true;
                    }
                    (committed.and(Err(error)), false, None)
                }
            }
            Err(error) => {
                provider_requires_stop = error_requires_stop(&error);
                if is_reopen(&error) {
                    (Err(error), false, None)
                } else {
                    let persisted = execution_turn
                        .fail_without_checkpoint()
                        .instrument(turn_span.clone())
                        .await;
                    (persisted.and(Err(error)), false, None)
                }
            }
        };
        let committed_failure = match &outcome {
            Err(error) if terminal_failure_committed && execution_operation.is_some() => {
                Some(run_failure(error))
            }
            _ => None,
        };
        let outcome = match outcome {
            Err(NanocodeError::TurnStopped) => Err(NanocodeError::TurnStopped),
            outcome => {
                self.execution
                    .recover_failure(execution_operation.as_deref(), outcome)
                    .await
            }
        };
        let (terminal, failure) = match (&outcome, committed_failure) {
            (Ok(_), _) => ("completed", None),
            (Err(error @ (NanocodeError::TurnCancelled | NanocodeError::TurnStopped)), _) => {
                ("cancelled", Some(run_failure(error)))
            }
            (Err(NanocodeError::ReplayedExecutionFailed(_)), Some(failure)) => {
                ("failed", Some(failure))
            }
            (Err(error), _) => ("failed", Some(run_failure(error))),
        };
        let emitted = model.emit_terminal(terminal, failure);
        let outcome = match outcome {
            Err(error) if is_retry(&error) || is_reopen(&error) => Err(error),
            outcome => emitted.and(outcome),
        };
        if !self.intake.is_open()
            && !terminal_failure_committed
            && let Err(error) = &outcome
            && !matches!(
                error,
                NanocodeError::TurnCancelled | NanocodeError::TurnStopped
            )
        {
            self.shutdown_failures.push(error.to_string());
        }
        if outcome.is_err()
            && !terminal_failure_committed
            && let Some(base_checkpoint) = execution_base_checkpoint
        {
            self.latest_fork_checkpoint = base_checkpoint;
            self.reset_model(model);
        }
        model.set_events(self.events.clone());
        turn_span.record(
            "status",
            if was_cancelled {
                "cancelled"
            } else if outcome.is_ok() {
                "completed"
            } else {
                "failed"
            },
        );
        turn_span.record(
            "otel.status_code",
            if outcome.is_ok() { "OK" } else { "ERROR" },
        );
        let reopen_after_turn = provider_requires_stop || outcome_requires_reopen(&outcome);
        if self.intake.is_open() && reopen_after_turn {
            self.begin_shutdown().await;
        }
        drop(result.send(outcome));
        if reopen_after_turn {
            for (_, message_result) in self.pending_developer_messages.drain(..) {
                message_result.fail(NanocodeError::AgentStopped);
            }
        }
        self.developer_checkpoint_ready =
            !reopen_after_turn && (terminal_failure_committed || execution_operation.is_none());
        if let Some(cancel_result) = cancel_result {
            let outcome = cancellation_persisted.unwrap_or_else(|| {
                if was_cancelled {
                    Ok(())
                } else {
                    Err(NanocodeError::TurnNotCancellable)
                }
            });
            drop(cancel_result.send(outcome));
        }
    }
}

enum Intake {
    Open,
    Closed,
    Detached,
}

impl Intake {
    const fn is_open(&self) -> bool {
        matches!(self, Self::Open)
    }

    const fn close(&mut self) {
        if self.is_open() {
            *self = Self::Closed;
        }
    }
}

fn is_reopen(error: &NanocodeError) -> bool {
    matches!(
        error.execution_policy_disposition(),
        Some(crate::ExecutionPolicyDisposition::Reopen)
    )
}

fn is_retry(error: &NanocodeError) -> bool {
    matches!(
        error.execution_policy_disposition(),
        Some(crate::ExecutionPolicyDisposition::Retry)
    )
}

fn duplicate_policy_error(error: &NanocodeError) -> NanocodeError {
    match error {
        NanocodeError::ExecutionPolicy {
            layer,
            disposition,
            source,
        } => NanocodeError::ExecutionPolicy {
            layer,
            disposition: *disposition,
            source: Arc::clone(source),
        },
        error => NanocodeError::InvalidExecutionPolicy(error.to_string()),
    }
}

fn complete_developer_message(
    result: DeveloperMessageResult,
    committed: Result<()>,
    context: impl FnOnce() -> Result<AgentSessionContext>,
) -> bool {
    match result {
        DeveloperMessageResult::Context(result) => {
            let outcome = committed.and_then(|()| context());
            let reopen = outcome_requires_reopen(&outcome);
            drop(result.send(outcome));
            reopen
        }
        DeveloperMessageResult::Notice { result, .. } => {
            let outcome = committed.map(|()| true);
            let reopen = outcome_requires_reopen(&outcome);
            drop(result.send(outcome));
            reopen
        }
    }
}

fn outcome_requires_reopen<T>(outcome: &Result<T>) -> bool {
    outcome
        .as_ref()
        .is_err_and(|error| is_reopen(error) || error_requires_stop(error))
}

fn error_requires_stop(error: &NanocodeError) -> bool {
    match error {
        NanocodeError::CompactionFailed {
            requires_session_stop,
            ..
        } => *requires_session_stop,
        NanocodeError::Shutdown(source) => error_requires_stop(source),
        _ => error
            .responses_error()
            .is_some_and(|source| source.is_misalignment_policy_violation()),
    }
}

#[allow(clippy::too_many_arguments)]
async fn accept_turn_steer(
    events: &EventSink,
    steers: &SteerSender,
    preempt: &watch::Sender<u64>,
    accepted: &mut Vec<(Option<String>, SteerReceipt)>,
    id: Option<String>,
    execution_turn: &ExecutionTurn,
    model_call_index: &std::sync::atomic::AtomicU32,
    prompt: Prompt,
) -> Result<()> {
    let steers = steers.upgrade().ok_or(NanocodeError::TurnNotSteerable)?;
    accepted.retain(|receipt| receipt.1.delivery.get() == SteerDelivery::Pending);
    let call_index = model_call_index.load(std::sync::atomic::Ordering::Acquire);
    let Some(steer) = execution_turn
        .accept_steer(prompt.clone(), id.clone(), call_index)
        .await?
    else {
        return Ok(());
    };
    Execution::accepted_input(events, &prompt, "steer", id.as_deref())?;
    accepted.push((
        id,
        SteerReceipt {
            durable_index: steer.durable_index,
            delivery: Arc::clone(&steer.delivery),
        },
    ));
    steers.push(steer);
    preempt.send_modify(|generation| *generation = generation.wrapping_add(1));
    Ok(())
}

fn settle_cancelled_queued_turn(
    queued_turns: &mut VecDeque<QueuedTurn>,
    target: TurnKey,
    recovered: bool,
    committed: bool,
    config: &ModelConfig,
) -> bool {
    let durable = queued_turns.iter().position(|q| {
        matches!(q.state, QueuedState::Pending)
            && q.turn.key == target
            && q.turn.execution_operation.is_some()
    });
    match durable {
        Some(position) if committed => {
            let Some(queued) = queued_turns.remove(position) else {
                return false;
            };
            let outcome = emit_replayed_terminal(
                &queued.turn.events,
                config,
                queued.turn.thinking.unwrap_or(config.thinking),
                "cancelled",
                &TurnUsage::default(),
            )
            .and(Err(NanocodeError::TurnCancelled));
            drop(queued.turn.result.send(outcome));
            true
        }
        _ => cancel_queued_turn(queued_turns, target, !recovered),
    }
}

enum AdmissionReply {
    Prompt(oneshot::Sender<Result<String>>),
    Route(oneshot::Sender<Result<PromptRouteKind>>),
}

impl AdmissionReply {
    fn send_ok(self, operation_id: String) -> bool {
        match self {
            Self::Prompt(tx) => tx.send(Ok(operation_id)).is_ok(),
            Self::Route(tx) => tx
                .send(Ok(PromptRouteKind::Started {
                    request_id: Some(operation_id),
                }))
                .is_ok(),
        }
    }

    fn send_err(self, error: NanocodeError) {
        match self {
            Self::Prompt(tx) => drop(tx.send(Err(error))),
            Self::Route(tx) => drop(tx.send(Err(error))),
        }
    }
}

pub(super) fn agent_session_context(
    checkpoint: Option<&CommittedSession>,
    configured_workspace: Option<&str>,
    context_source: &ContextSource,
) -> Result<AgentSessionContext> {
    let workspace = checkpoint
        .map(|checkpoint| checkpoint.model().workspace().to_owned())
        .or_else(|| configured_workspace.map(str::to_owned))
        .map_or_else(|| context_source.resolve_workspace(None), Ok)?;
    let workspace = context_source
        .working_directory()
        .map_or(workspace, str::to_owned);
    Ok(AgentSessionContext::from_backend(
        workspace,
        checkpoint.map_or_else(Vec::new, |checkpoint| checkpoint.model().snapshot_history()),
    ))
}

fn set_compaction_thinking(
    config: &mut Arc<ModelConfig>,
    model: Model,
    thinking: Option<Thinking>,
) -> Result<()> {
    if let Some(thinking) = thinking {
        validate_model_thinking(model, thinking)?;
    }
    if config.compaction_thinking != thinking {
        Arc::make_mut(config).compaction_thinking = thinking;
    }
    Ok(())
}
