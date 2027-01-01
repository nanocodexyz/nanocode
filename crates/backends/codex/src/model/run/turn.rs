use super::*;
use crate::ErrorExt as _;
use crate::agent::execution::{ExecutionFuture, SteerDelivery};
use crate::client::events::RunFailure;
use crate::client::transport::layer::origin;
use nanocode_agent_config::configuration::run_failure;

impl ModelRun {
    fn start_timing(&mut self) {
        self.started_at = Instant::now();
        self.x.operation_started_at = nanocode_platform::system_time()
            .duration_since(UNIX_EPOCH)
            .ok();
        self.x.elapsed_before_attempt = Duration::ZERO;
    }

    fn begin_run(
        &mut self,
        task: &Prompt,
        workspace: Option<&str>,
        thinking: Thinking,
        service_tier: ServiceTier,
    ) -> Result<()> {
        self.thinking = thinking;
        self.service_tier = service_tier;
        self.start_timing();
        self.stats = RunStats::default();
        self.events.emit(
            AgentEventKind::RunStarted,
            json!({
                "mode": "openai_model",
                "model": self.model.as_str(),
                "reasoning_mode": self.config.reasoning_mode.as_str(),
                "effort": self.thinking.as_str(),
                "transport": self.config.responses_transport.as_str(),
                "orchestration": ModelConfig::orchestration(),
                "websocket_url": display_endpoint(self.responses_endpoint()),
                "workspace": self.context_source.working_directory().or(workspace),
                "instruction_bytes": task.text_bytes(),
            }),
        )?;
        Ok(())
    }

    fn emit_run_error(&self, error: &NanocodeError) -> Result<()> {
        self.events.emit(
            AgentEventKind::RunError,
            json!({ "message": error.to_string() }),
        )?;
        Ok(())
    }

    fn finish_turn_usage(&mut self) -> TurnUsage {
        self.record_transport();
        let usage = self.stats.turn_usage();
        record_turn_usage(&nanocode_trace::Span::current(), &usage);
        usage
    }

    fn finish_session(
        &mut self,
        session: ModelSessionState,
        preserve_delta: bool,
    ) -> ModelCheckpoint {
        let checkpoint = session.checkpoint(preserve_delta, self.global_instructions.clone());
        self.session = Some(session);
        checkpoint
    }

    async fn append_user_prompt(
        &mut self,
        conversation: &mut ConversationState,
        task: &Prompt,
    ) -> Result<()> {
        let user_content = self
            .x
            .images
            .prepare_user_input(&task.instruction)
            .await
            .map_err(nanocode_durability::agent_store_error)?;
        conversation
            .managed
            .append(prompt_messages(task, user_content));
        Ok(())
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) async fn compact(
        &mut self,
        requested_workspace: Option<Arc<str>>,
        thinking: Thinking,
        service_tier: ServiceTier,
        logical_turn: u64,
        cancel: &mut nanocode_sync::oneshot::Receiver<()>,
        execution_steps: Option<ExecutionSteps>,
        instructions: Option<&str>,
    ) -> Result<ModelCompactOutcome> {
        let configured = (Arc::clone(&self.config), self.model);
        let origin = origin::Origin {
            context: self.host_context.clone(),
            session: Some(Arc::from(self.events.request_id())),
        };
        let execution: ExecutionFuture<'_, Result<ModelCompactOutcome>> =
            Box::pin(self.compact_inner(
                requested_workspace,
                thinking,
                service_tier,
                logical_turn,
                cancel,
                execution_steps,
                instructions,
            ));
        let outcome = origin.scope(execution).await;
        self.restore_runtime(configured, logical_turn)?;
        outcome
    }

    #[expect(clippy::too_many_arguments)]
    async fn compact_inner(
        &mut self,
        requested_workspace: Option<Arc<str>>,
        thinking: Thinking,
        service_tier: ServiceTier,
        logical_turn: u64,
        cancel: &mut nanocode_sync::oneshot::Receiver<()>,
        execution_steps: Option<ExecutionSteps>,
        instructions: Option<&str>,
    ) -> Result<ModelCompactOutcome> {
        self.execution_steps = execution_steps;
        self.thinking = thinking;
        self.service_tier = service_tier;
        self.start_timing();
        self.stats = RunStats::default();
        self.x.transport_baseline = self.transport_stats.snapshot();
        let restored = self
            .restore_execution(requested_workspace.as_deref(), logical_turn)
            .await?;
        let resumed = restored.is_some();
        let mut session = match restored {
            Some((session, ExecutionPhase::Compact)) => session,
            Some(_) => {
                return Err(NanocodeError::InvalidExecutionPolicy(
                    "invalid compaction continuation".into(),
                ));
            }
            None => match self.session.take() {
                Some(session) => session,
                None => self.empty_session(requested_workspace.as_deref())?,
            },
        };
        session.factory = session.factory.for_logical_turn(logical_turn);
        if let Err(error) = session.validate_workspace(requested_workspace.as_deref()) {
            let checkpoint = self.finish_session(session, false);
            return Ok(ModelCompactOutcome::Failed { error, checkpoint });
        }
        session
            .conversation
            .prepare_request_policy(self.continuation_policy());
        if !resumed {
            self.retain_execution(&mut session, ExecutionPhase::Compact)
                .await?;
        }
        let active_tokens = session.conversation.managed.active_context_tokens();
        let limit = self
            .auto_compact_token_limit()
            .unwrap_or(self.config.context_window_tokens);
        let compacted = {
            let fut = self.perform_compaction(
                self.stats.model_calls,
                session.conversation.managed.compaction_request(),
                active_tokens,
                limit,
                &session.factory,
                self.compaction_effort(&session.conversation.reasoning),
                instructions,
            );
            let mut fut = std::pin::pin!(fut);
            nanocode_sync::select! {
                _ = &mut *cancel => None,
                outcome = &mut fut => Some(outcome),
            }
        };
        let Some(compacted) = compacted else {
            session.conversation.managed.reset_for_full_request();
            return Ok(ModelCompactOutcome::Cancelled(
                self.finish_session(session, false),
            ));
        };
        let outcome = match compacted {
            Ok(outcome) => outcome,
            Err(error) => {
                session
                    .conversation
                    .managed
                    .repair_rejected_request(error.rejected_request_repair());
                session.conversation.managed.reset_for_full_request();
                let checkpoint = self.finish_session(session, false);
                return Ok(ModelCompactOutcome::Failed { error, checkpoint });
            }
        };
        self.apply_compaction(&mut session, CompactionPhase::PreTurn, false, outcome)
            .await?;
        session.conversation.managed.commit_tail();
        session.context.require_full_reinjection();
        session.preserve_inherited_delta = false;
        Ok(ModelCompactOutcome::Completed(
            self.finish_session(session, false),
        ))
    }

    pub(crate) fn emit_cancelled_before_start(
        &mut self,
        task: &Prompt,
        workspace: Option<&str>,
        thinking: Thinking,
        service_tier: ServiceTier,
        error: &NanocodeError,
    ) -> Result<()> {
        self.begin_run(task, workspace, thinking, service_tier)?;
        self.emit_run_error(error)?;
        record_turn_usage(&nanocode_trace::Span::current(), &self.stats.turn_usage());
        self.emit_terminal("cancelled", Some(run_failure(error)))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn emit_failed_before_start(
        &mut self,
        task: &Prompt,
        workspace: Option<&str>,
        thinking: Thinking,
        service_tier: ServiceTier,
        error: &NanocodeError,
    ) -> Result<()> {
        if matches!(
            error.execution_policy_disposition(),
            Some(
                crate::ExecutionPolicyDisposition::Retry
                    | crate::ExecutionPolicyDisposition::Reopen
            )
        ) {
            return Ok(());
        }
        self.begin_run(task, workspace, thinking, service_tier)?;
        self.emit_run_error(error)?;
        self.emit_terminal("failed", Some(run_failure(error)))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn execute(
        &mut self,
        task: Prompt,
        workspace: Option<Arc<str>>,
        thinking: Thinking,
        service_tier: ServiceTier,
        logical_turn: u64,
        steering: TurnSteering,
        mut cancel: nanocode_sync::oneshot::Receiver<CancelKind>,
        fork_snapshots: watch::Sender<Option<ModelCheckpoint>>,
        execution_steps: Option<ExecutionSteps>,
    ) -> Result<ModelTurnOutcome> {
        self.execution_steps = execution_steps;
        self.x.instruction_revision = task.instruction_revision();
        self.x.turn_compaction = TurnCompaction::default();
        if let Some(tools) = &self.active_tools {
            tools.begin_turn();
        }
        self.x.transport_baseline = self.transport_stats.snapshot();
        self.begin_run(&task, workspace.as_deref(), thinking, service_tier)?;
        let configured = (Arc::clone(&self.config), self.model);
        let origin = origin::Origin {
            context: self.host_context.clone(),
            session: Some(Arc::from(self.events.request_id())),
        };
        let execution: ExecutionFuture<'_, Result<ModelTaskOutcome>> = Box::pin(self.execute_task(
            task,
            workspace,
            logical_turn,
            steering,
            &mut cancel,
            &fork_snapshots,
        ));
        let outcome = origin.scope(execution).await;
        self.restore_runtime(configured, logical_turn)?;
        match outcome {
            Ok(ModelTaskOutcome::Completed(final_message)) => {
                self.terminate_turn_cells().await;
                let usage = self.finish_turn_usage();
                let checkpoint = self.commit_checkpoint()?;
                Ok(ModelTurnOutcome::Completed(CompletedModelTurn {
                    final_message,
                    usage,
                    checkpoint,
                }))
            }
            Ok(ModelTaskOutcome::Cancelled(kind)) => {
                self.terminate_turn_cells().await;
                let settled = self.settled_aborts().await?;
                let checkpoint = self
                    .commit_interrupted_checkpoint(settled, kind == CancelKind::User)
                    .await?;
                self.emit_run_error(&NanocodeError::TurnCancelled)?;
                self.finish_turn_usage();
                Ok(ModelTurnOutcome::Cancelled(checkpoint))
            }
            Err(error) => {
                let error = if error
                    .responses_error()
                    .is_some_and(ResponsesError::is_interrupted)
                {
                    NanocodeError::TurnStopped
                } else {
                    error
                };
                if self.execution_steps.is_some()
                    && error.execution_policy_disposition()
                        == Some(crate::ExecutionPolicyDisposition::Reopen)
                {
                    if let Some(tools) = &self.active_tools {
                        tools.cancel_turn().await;
                    }
                    return Err(error);
                }
                let context_overflow = error
                    .responses_error()
                    .is_some_and(ResponsesError::is_context_window_exceeded);
                if context_overflow && let Some(session) = &mut self.session {
                    session.conversation.force_compaction = true;
                }
                let checkpoint = if self.active_tool_calls.is_empty() {
                    self.detach_turn_cells().await;
                    self.finish_active_tool_batch_wall();
                    if let Some(session) = &mut self.session {
                        session
                            .conversation
                            .managed
                            .repair_rejected_request(error.rejected_request_repair());
                        session.conversation.managed.commit_interrupted();
                        session.preserve_inherited_delta = false;
                    }
                    self.session
                        .as_ref()
                        .map(|s| s.checkpoint(false, self.global_instructions.clone()))
                } else {
                    let terminal = !matches!(error, NanocodeError::TurnStopped)
                        && !matches!(
                            error.execution_policy_disposition(),
                            Some(crate::ExecutionPolicyDisposition::Retry)
                        );
                    self.terminate_turn_cells().await;
                    let settled = self.settled_aborts().await?;
                    Some(
                        self.commit_interrupted_checkpoint(settled, terminal)
                            .await?,
                    )
                };
                if context_overflow && checkpoint.is_some() {
                    super::facts::fact_context_overflow(
                        self.execution_steps.as_ref(),
                        self.x.defaults,
                    )
                    .await?;
                }
                self.emit_run_error(&error)?;
                self.finish_turn_usage();
                match checkpoint {
                    Some(checkpoint) => Ok(ModelTurnOutcome::Failed { error, checkpoint }),
                    None => Err(error),
                }
            }
        }
    }

    async fn detach_turn_cells(&mut self) {
        let Some(tools) = &self.active_tools else {
            return;
        };
        let (events, indices) = (self.events.clone(), self.tool_call_indices.clone());
        tools
            .detach_turn_with_updates(&mut |origin| {
                Box::new(DetachedNestedToolEvents::new(
                    events.clone(),
                    indices.clone(),
                    origin,
                ))
            })
            .await;
    }

    async fn terminate_turn_cells(&mut self) {
        let Some(tools) = &self.active_tools else {
            return;
        };
        let mut observer = TurnTeardownEvents::new(
            &self.events,
            &self.tool_call_indices,
            &self.active_tool_calls,
        );
        tools.cancel_turn_with_updates(&mut observer).await;
        let terminated = std::mem::take(&mut observer.terminated);
        drop(observer);
        self.x.terminated_cell_output.extend(terminated);
    }

    fn append_notice(
        &self,
        conversation: &mut ConversationState,
        call_index: u32,
        text: &str,
    ) -> Result<()> {
        self.events.emit(
            AgentEventKind::ContextNotice,
            json!({
                "after_model_call_index": call_index,
                "role": "user",
                "text": text,
            }),
        )?;
        conversation.managed.append([context_notice(text)]);
        Ok(())
    }

    pub(crate) fn emit_terminal(
        &self,
        status: &'static str,
        failure: Option<RunFailure>,
    ) -> Result<()> {
        let usage = self.stats.turn_usage();
        let kind = if status == "completed" {
            AgentEventKind::RunCompleted
        } else {
            AgentEventKind::RunFailed
        };
        self.events.emit(
            kind,
            terminal_payload(
                (status, failure),
                self.x
                    .elapsed_before_attempt
                    .saturating_add(self.started_at.elapsed()),
                &self.config,
                self.model,
                self.thinking,
                &self.stats,
                &usage,
            ),
        )?;
        Ok(())
    }

    async fn prepare_follow_on_turn(
        &mut self,
        session: &mut ModelSessionState,
        task: &Prompt,
        cancel: &mut nanocode_sync::oneshot::Receiver<CancelKind>,
        fork_snapshots: &watch::Sender<Option<ModelCheckpoint>>,
    ) -> Result<Option<CancelKind>> {
        let compacted = {
            let fut = self.maybe_compact(
                self.stats.model_calls,
                session,
                fork_snapshots,
                CompactionPhase::PreTurn,
            );
            let mut fut = std::pin::pin!(fut);
            nanocode_sync::select! {
                kind = &mut *cancel => Err(kind.unwrap_or(CancelKind::Stop)),
                outcome = &mut fut => Ok(outcome?),
            }
        };
        let compacted = match compacted {
            Ok(compacted) => compacted,
            Err(kind) => {
                self.append_user_prompt(&mut session.conversation, task)
                    .await?;
                return Ok(Some(kind));
            }
        };
        if compacted || session.preserve_inherited_delta {
            session.preserve_inherited_delta = false;
        } else {
            session.conversation.managed.clear_delta();
        }
        if compacted {
            session.context.require_full_reinjection();
        }
        let current_context = session.context.capture(
            &session.tools.context_directory(),
            &session.tools.context_shell(),
            self.context_source.execution_environment(),
        );
        let canonical_context = current_context.full_item();
        let host_instructions = self.config.host_instructions();
        match session.context.update(current_context) {
            Some(update) if update.full => {
                session.conversation.append_canonical_context(
                    developer_context(
                        &self.config,
                        self.thinking,
                        session.tools.contains("spawn_agent"),
                    ),
                    update.item,
                );
                session
                    .context
                    .observe_host_instructions(&host_instructions);
                session
                    .context
                    .observe_persistent_mode(persistent_mode_instructions(
                        &self.config,
                        self.thinking,
                    ));
            }
            update => {
                if let Some(update) = update {
                    session.conversation.managed.append([update.item]);
                }
                session.conversation.canonical_context = Arc::new(canonical_context);
                if session
                    .context
                    .observe_host_instructions(&host_instructions)
                    && !host_instructions.is_empty()
                {
                    session
                        .conversation
                        .managed
                        .append([host_context(host_instructions)]);
                }
            }
        }
        self.append_user_prompt(&mut session.conversation, task)
            .await?;
        Ok(None)
    }

    async fn execute_task(
        &mut self,
        task: Prompt,
        requested_workspace: Option<Arc<str>>,
        logical_turn: u64,
        steering: TurnSteering,
        cancel: &mut nanocode_sync::oneshot::Receiver<CancelKind>,
        fork_snapshots: &watch::Sender<Option<ModelCheckpoint>>,
    ) -> Result<ModelTaskOutcome> {
        let restored = self
            .restore_execution(requested_workspace.as_deref(), logical_turn)
            .await?;
        let resumed = restored.is_some();
        let (mut session, phase) = if let Some((session, saved_phase)) = restored {
            self.session = None;
            (session, saved_phase)
        } else if let Some(mut session) = self.session.take() {
            session.factory = session.factory.for_logical_turn(logical_turn);
            if let Err(error) = session.validate_workspace(requested_workspace.as_deref()) {
                self.session = Some(session);
                return Err(error);
            }
            session
                .conversation
                .prepare_request_policy(self.continuation_policy());
            (session, ExecutionPhase::PrepareTurn)
        } else {
            let workspace = requested_workspace.map_or_else(
                || self.context_source.resolve_workspace(None),
                |w| Ok(w.to_string()),
            )?;
            let selected_agents_md = self
                .context_source
                .project_instructions(&workspace)
                .map(Arc::<str>::from);
            let (tools, factory) = self.session_tools(&workspace)?;
            let control = tools.control();
            control.begin_turn();
            self.active_tools = Some(control);
            let user_content = self
                .x
                .images
                .prepare_user_input(&task.instruction)
                .await
                .map_err(nanocode_durability::agent_store_error)?;
            let mut context = ContextState::new(selected_agents_md, ContextBaseline::Missing);
            context.observe_host_instructions(&self.config.host_instructions());
            context
                .observe_persistent_mode(persistent_mode_instructions(&self.config, self.thinking));
            let snapshot = context.capture(
                &tools.context_directory(),
                &tools.context_shell(),
                self.context_source.execution_environment(),
            );
            let mut history = task_input(
                &self.config,
                self.thinking,
                &task,
                user_content,
                &snapshot,
                tools.contains("spawn_agent"),
            );
            let mut pending = std::mem::take(&mut self.x.pending_developer_messages);
            for item in &mut pending {
                assign_missing_response_item_id(item);
            }
            let client_authored = pending
                .iter()
                .filter_map(|i| i.id().map(ToString::to_string))
                .collect();
            history.splice(2..2, pending);
            context.establish(snapshot);
            let mut conversation = ConversationState::new(history)?;
            conversation
                .managed
                .restore_client_authored(client_authored);
            conversation.prepare_request_policy(self.continuation_policy());
            let mut session = ModelSessionState {
                workspace,
                tools,
                factory: factory.for_logical_turn(logical_turn),
                conversation,
                context,
                preserve_inherited_delta: false,
            };
            Self::publish_fork_snapshot(
                &mut session,
                fork_snapshots,
                self.global_instructions.as_ref(),
            );
            (session, ExecutionPhase::Warmup)
        };

        if !resumed {
            if phase == ExecutionPhase::Warmup && !self.sends_warmup() {
                session.conversation.managed.commit_tail();
            } else {
                self.retain_execution(&mut session, phase).await?;
            }
        }
        match phase {
            ExecutionPhase::PrepareTurn => {
                match self
                    .prepare_follow_on_turn(&mut session, &task, cancel, fork_snapshots)
                    .await
                {
                    Ok(None) => {}
                    Ok(Some(kind)) => {
                        self.session = Some(session);
                        return Ok(ModelTaskOutcome::Cancelled(kind));
                    }
                    Err(error) => {
                        self.session = Some(session);
                        return Err(error);
                    }
                }
            }
            ExecutionPhase::Warmup => {
                let request_effort = session.conversation.reasoning.request_effort(
                    self.model,
                    self.thinking,
                    self.config.supports_reasoning_effort_updates(self.model),
                );
                let warmup = {
                    let fut = self.perform_warmup(&session.factory, request_effort);
                    let mut fut = std::pin::pin!(fut);
                    nanocode_sync::select! {
                        kind = &mut *cancel => Err(kind.unwrap_or(CancelKind::Stop)),
                        outcome = &mut fut => Ok(outcome),
                    }
                };
                match warmup {
                    Err(kind) => {
                        self.session = Some(session);
                        return Ok(ModelTaskOutcome::Cancelled(kind));
                    }
                    Ok(Ok(outcome)) => {
                        if outcome.baseline_established {
                            session.conversation.reasoning.pin(
                                self.model,
                                self.thinking,
                                self.config.supports_reasoning_effort_updates(self.model),
                            );
                        }
                        session
                            .conversation
                            .managed
                            .observe_server_reasoning(outcome.server_reasoning_included);
                        if let Some(id) = outcome.response_id {
                            session.conversation.managed.set_previous_response_id(id);
                        } else {
                            session.conversation.managed.reset_for_full_request();
                            self.stats.last_response_id = None;
                        }
                    }
                    Ok(Err(error))
                        if error.responses_error().is_some()
                            && !error
                                .responses_error()
                                .is_some_and(ResponsesError::is_misalignment_policy_violation) =>
                    {
                        session.conversation.managed.reset_for_full_request();
                        self.stats.last_response_id = None;
                    }
                    Ok(Err(error)) => {
                        self.session = Some(session);
                        return Err(error);
                    }
                }
            }
            ExecutionPhase::Generate => {}
            ExecutionPhase::Compact => {
                return Err(NanocodeError::InvalidExecutionPolicy(
                    "invalid turn continuation".into(),
                ));
            }
        }

        let outcome = {
            let fut = self.drive_session(
                &mut session,
                steering,
                resumed && phase == ExecutionPhase::Generate,
                fork_snapshots,
            );
            let mut fut = std::pin::pin!(fut);
            nanocode_sync::select! {
                kind = &mut *cancel => Err(kind.unwrap_or(CancelKind::Stop)),
                outcome = &mut fut => Ok(outcome),
            }
        };
        self.session = Some(session);
        match outcome {
            Ok(outcome) => outcome.map(ModelTaskOutcome::Completed),
            Err(kind) => Ok(ModelTaskOutcome::Cancelled(kind)),
        }
    }

    pub(super) fn continuation_policy(&self) -> ContinuationPolicy {
        ContinuationPolicy {
            model: self.model,
            thinking: self.thinking,
            service_tier: self.service_tier,
            reasoning_effort_updates: self.config.supports_reasoning_effort_updates(self.model),
        }
    }

    fn commit_checkpoint(&mut self) -> Result<ModelCheckpoint> {
        let session = self
            .session
            .as_mut()
            .ok_or(NanocodeError::InvalidAttemptState {
                detail: "completed turn did not have a model session",
            })?;
        if self.stats.last_response_id.is_some() && !session.preserve_inherited_delta {
            session.conversation.commit()?;
        } else {
            session.conversation.managed.commit_tail();
        }
        Ok(session.checkpoint(
            session.preserve_inherited_delta,
            self.global_instructions.clone(),
        ))
    }

    async fn commit_interrupted_checkpoint(
        &mut self,
        mut settled: HashMap<String, ResponseItem>,
        settle_facts: bool,
    ) -> Result<ModelCheckpoint> {
        let mut aborted_outputs = Vec::with_capacity(self.active_tool_calls.len());
        let mut terminated = std::mem::take(&mut self.x.terminated_cell_output);
        let settle_unknown =
            settle_facts && !crate::sim::mutated(crate::sim::Mutation::CancelLeavesToolUnsettled);
        for call in std::mem::take(&mut self.active_tool_calls) {
            if let Some(completed) = call.completion.take() {
                aborted_outputs.extend(self.finish_completed_tool_call(completed, &call.progress)?);
                continue;
            }
            for (nested_id, nested_tool, nested_started) in
                self.finish_active_tool_progress(&call.progress)
            {
                let started_after_ns = u64::try_from(
                    nested_started
                        .saturating_duration_since(call.started_at)
                        .as_nanos(),
                )
                .unwrap_or(u64::MAX);
                self.emit_cancelled_tool_result(
                    &nested_id,
                    &nested_tool,
                    nested_started,
                    Some(started_after_ns),
                    false,
                    None,
                    None,
                )?;
            }
            self.finish_cancelled_tool_work(&call);
            let partial = match terminated
                .iter()
                .position(|(origin, _)| *origin == call.call_id)
            {
                Some(i) => Some(terminated.remove(i).1),
                None if call.name == "wait" && !terminated.is_empty() => {
                    Some(terminated.remove(0).1)
                }
                None => None,
            };
            let duration_ns = elapsed_ns(call.started_at);
            let output = self.emit_cancelled_tool_result(
                &call.call_id,
                &call.name,
                call.started_at,
                None,
                call.shell_abort_format,
                Some(&call.span),
                partial.as_deref(),
            )?;
            if let Some(item) = settled.remove(&call.call_id) {
                aborted_outputs.push(item);
                continue;
            }
            let output = if settle_unknown && let Some(steps) = &self.execution_steps {
                let output = match output {
                    ToolOutputBody::Text(mut text) => {
                        text.push('\n');
                        text.push_str(crate::model::CANCELLED_UNKNOWN);
                        ToolOutputBody::Text(text)
                    }
                    other => other,
                };
                let committed = super::facts::fact_result_unknown(
                    steps,
                    &call.call_id,
                    &call.name,
                    &output,
                    duration_ns,
                )
                .await?;
                if committed && matches!(call.kind, CodeCallKind::ToolSearch) {
                    let items = [tool_search_output(call.call_id.clone(), Vec::new())];
                    super::facts::fact_rendered(steps, &call.call_id, &items).await?;
                }
                output
            } else {
                output
            };
            aborted_outputs.push(tool_output(call.kind, call.call_id, &output));
        }
        self.finish_active_tool_batch_wall();
        let session = self
            .session
            .as_mut()
            .ok_or(NanocodeError::InvalidAttemptState {
                detail: "interrupted turn did not have a model session",
            })?;
        session.conversation.managed.append(aborted_outputs);
        session.conversation.managed.append([turn_aborted()]);
        session.conversation.managed.commit_interrupted();
        Ok(session.checkpoint(false, self.global_instructions.clone()))
    }

    async fn settled_aborts(&mut self) -> Result<HashMap<String, ResponseItem>> {
        let Some(steps) = self.execution_steps.clone() else {
            return Ok(HashMap::new());
        };
        let open = self
            .active_tool_calls
            .iter()
            .map(|c| c.call_id.clone())
            .collect();
        super::facts::settled_aborts(&steps, self.session.as_ref().map(|s| &s.tools), open).await
    }

    pub(super) fn publish_fork_snapshot(
        session: &mut ModelSessionState,
        snapshots: &watch::Sender<Option<ModelCheckpoint>>,
        global_instructions: Option<&Arc<str>>,
    ) {
        session.conversation.managed.commit_tail();
        snapshots.send_replace(Some(session.checkpoint(true, global_instructions.cloned())));
    }

    fn append_persistent_context(
        &self,
        session: &mut ModelSessionState,
        new_turn: bool,
    ) -> Result<()> {
        let current = persistent_mode_instructions(&self.config, self.thinking);
        let previous = session.context.observe_persistent_mode(current.clone());
        if let Some(item) = persistent_mode_update(previous.as_deref(), current.as_deref()) {
            session.conversation.managed.append([item]);
        }
        let phase = if new_turn {
            BudgetPhase::Start
        } else {
            BudgetPhase::Continue
        };
        if let Some(item) = self.turn_budget(&session.conversation, phase)? {
            session.conversation.managed.append([item]);
        }
        Ok(())
    }

    pub(super) fn turn_budget(
        &self,
        conversation: &ConversationState,
        phase: BudgetPhase,
    ) -> Result<Option<ResponseItem>> {
        let Some(budget) = ModelConfig::persistent_turn_budget(self.model).filter(|_| self.x.root)
        else {
            return Ok(None);
        };
        persistent_budget_update(
            budget,
            self.thinking == Thinking::Persistent,
            conversation.managed.history(),
            phase,
            nanocode_platform::system_time(),
        )
    }

    async fn drive_session(
        &mut self,
        session: &mut ModelSessionState,
        steering: TurnSteering,
        resumed: bool,
        fork_snapshots: &watch::Sender<Option<ModelCheckpoint>>,
    ) -> Result<String> {
        if !crate::sim::mutated(crate::sim::Mutation::ResumedDeltaReplayed) {
            session.preserve_inherited_delta = false;
        }
        let TurnSteering {
            receiver: steers,
            retained,
            mut preempt,
            instant_tool_steering,
            model_call_index,
            ending,
        } = steering;

        let next_call = self.stats.model_calls + 1;
        let mut pending_steers: VecDeque<_> = retained
            .into_iter()
            .filter(|s| !resumed || !s.model_call_index.is_some_and(|i| i <= next_call))
            .collect();
        model_call_index.store(next_call, std::sync::atomic::Ordering::Release);
        self.prompt_cache.publish_live(None);
        let (mut first_batch, mut reprompted, mut refusal_nudged, mut incomplete_nudged) =
            (true, false, false, false);
        let mut finish_check = FinishCheck::Due;
        let mut persistence_final: Option<String> = None;
        let mut commentary_only_loops = 0_usize;
        let mut acted = resumed;
        loop {
            let call_index = self.stats.model_calls + 1;
            let mut admitted = None;
            if first_batch && resumed {
                session.conversation.reasoning.pin(
                    self.model,
                    self.thinking,
                    self.config.supports_reasoning_effort_updates(self.model),
                );
            } else {
                let delivered = self.stats.steers;
                model_call_index.store(call_index, std::sync::atomic::Ordering::Release);
                pending_steers.extend(steers.drain());
                self.drain_steers(&mut session.conversation, &mut pending_steers, call_index)
                    .await?;
                if self.stats.steers != delivered {
                    persistence_final = None;
                    session.tools.control().settle_preempt();
                }
                let history_len = session.conversation.managed.history().len();
                if let Some(update) = session.conversation.reasoning.sampling_update(
                    self.model,
                    self.thinking,
                    self.config.supports_reasoning_effort_updates(self.model),
                    history_len,
                ) {
                    session.conversation.managed.append([update]);
                }
                self.append_persistent_context(session, first_batch && !resumed)?;
                admitted = self.retain_before_model_call(session, call_index).await?;
            }
            first_batch = false;
            try_model_tool_contract(&session.tools, self.events.request_id())
                .map_err(NanocodeError::InvalidRequest)?;
            Self::publish_fork_snapshot(session, fork_snapshots, self.global_instructions.as_ref());
            let ModelCallOutcome {
                request,
                response,
                transport_continuation_valid,
                server_reasoning_included,
                images_omitted,
            } = self
                .perform_model_call(
                    call_index,
                    &session.workspace,
                    &session.conversation,
                    &session.factory,
                    admitted,
                    &mut refusal_nudged,
                )
                .await?;
            if images_omitted {
                session.conversation.managed.repair_rejected_request(
                    crate::client::__private::RejectedRequestRepair {
                        replace_images: true,
                        tool_definition: None,
                    },
                );
            }
            let TurnResult {
                id,
                end_turn,
                final_message,
                code_calls,
                output_items,
                usage,
                ..
            } = response;
            let has_refusal = output_items.iter().any(|item| {
                matches!(
                    item,
                    ResponseItem::Message { role: MessageRole::Assistant, content, .. }
                        if content.iter().any(|p| matches!(p, ContentItem::Refusal { .. }))
                )
            });
            let has_commentary = output_items.iter().any(|item| {
                matches!(
                    item,
                    ResponseItem::Message {
                        role: MessageRole::Assistant,
                        phase: Some(crate::client::MessagePhase::Commentary),
                        ..
                    }
                )
            });
            let end_turn = resolve_commentary_end_turn(
                end_turn,
                !code_calls.is_empty(),
                final_message.is_some(),
                has_commentary,
                &mut commentary_only_loops,
            );
            let previous_history = session.conversation.managed.shared_history();
            session
                .conversation
                .managed
                .complete_generation(
                    request,
                    transport_continuation_valid.then_some(id),
                    output_items,
                    usage.as_ref(),
                    server_reasoning_included,
                )
                .map_err(|_| NanocodeError::MalformedResponse {
                    detail: "completed turn did not have a response ID",
                })?;
            session.conversation.reasoning.reconcile_history_repair(
                previous_history.iter(),
                session.conversation.managed.history(),
            );
            if self.x.turn_compaction == TurnCompaction::AwaitingRelief
                && self
                    .auto_compact_token_limit()
                    .is_some_and(|l| session.conversation.managed.active_context_tokens() < l)
            {
                self.x.turn_compaction = TurnCompaction::Ready;
            }
            let continuing_commentary = code_calls.is_empty() && end_turn == Some(false);
            let checked_final = (!continuing_commentary)
                .then(|| finish_check.answer())
                .flatten();
            let nudged_final = (!continuing_commentary)
                .then(|| persistence_final.take())
                .flatten();
            acted |= !code_calls.is_empty();

            if code_calls.is_empty() {
                if !continuing_commentary {
                    loop {
                        pending_steers.retain(|s| s.delivery.get() != SteerDelivery::Withdrawn);
                        let queued = steers.drain();
                        if queued.is_empty() {
                            break;
                        }
                        pending_steers.extend(queued);
                    }
                }
                if continuing_commentary || !pending_steers.is_empty() {
                    if !continuing_commentary {
                        persistence_final = None;
                    }
                    session.conversation.managed.clear_delta();
                    self.maybe_compact(
                        call_index,
                        session,
                        fork_snapshots,
                        CompactionPhase::MidTurn,
                    )
                    .await?;
                    continue;
                }
                let message = final_message.filter(|m| !m.trim().is_empty());
                if let Some(nudged) = &nudged_final
                    && !crate::sim::mutated(crate::sim::Mutation::NudgeReplyReplacesFinal)
                {
                    info!(
                        target: "nanocode",
                        model_call_index = call_index,
                        "persistence notice answered without further work; keeping the final message before it"
                    );
                    return Ok(nudged.clone());
                }
                if message.is_none()
                    && let Some(kept) = checked_final.or(nudged_final)
                {
                    info!(
                        target: "nanocode",
                        model_call_index = call_index,
                        "completion notice answered with an empty reply; keeping the final message before it"
                    );
                    return Ok(kept);
                }
                let notice = if self.config.headless_tuning()
                    && !refusal_nudged
                    && (has_refusal
                        || message
                            .as_deref()
                            .is_some_and(nanocode_tool_host::deadline::is_soft_refusal))
                {
                    refusal_nudged = true;
                    persistence_final = message;
                    info!(
                        target: "nanocode",
                        model_call_index = call_index,
                        has_refusal,
                        "headless turn ended with a refusal in an authorized sandbox; continuing once"
                    );
                    Some(nanocode_tool_host::deadline::REFUSAL_RECOVERY_NUDGE.to_owned())
                } else if self.config.headless_tuning()
                    && !incomplete_nudged
                    && message
                        .as_deref()
                        .is_some_and(|m| self.x.persistence_nudge.matches(m))
                {
                    incomplete_nudged = true;
                    persistence_final = message;
                    info!(
                        target: "nanocode",
                        model_call_index = call_index,
                        "headless turn ended with a message that admits incomplete work; continuing once"
                    );
                    Some(nanocode_tool_host::deadline::PERSISTENCE_NUDGE.to_owned())
                } else if message.is_none() && !reprompted {
                    reprompted = true;
                    Some(empty_response(&self.tools).to_owned())
                } else if self.config.headless_tuning()
                    && self.config.finish_check
                    && self.x.finish_check
                    && acted
                    && matches!(finish_check, FinishCheck::Due)
                    && self.x.deadline.as_ref().is_some_and(|r| !r.last_passed())
                {
                    finish_check = FinishCheck::Asked(message);
                    Some(if self.config.persist_finish {
                        nanocode_tool_host::deadline::persisting_finish_notice(
                            self.x.deadline.as_ref(),
                            false,
                        )
                    } else {
                        nanocode_tool_host::deadline::finish_notice(self.x.deadline.as_ref(), false)
                    })
                } else {
                    if message.is_none() {
                        nanocode_trace::warn!(
                            target: "nanocode",
                            model_call_index = call_index,
                            "turn ended without a final message or exec call after the empty-response reprompt"
                        );
                    }
                    return Ok(message.unwrap_or_default());
                };
                if let Some(notice) = notice {
                    session.conversation.managed.clear_delta();
                    self.append_notice(&mut session.conversation, call_index, &notice)?;
                    continue;
                }
            }

            session.conversation.managed.clear_delta();
            self.prompt_cache.publish_live(Some(
                session.checkpoint(true, self.global_instructions.clone()),
            ));
            let history = code_calls
                .iter()
                .any(|c| c.name == "exec")
                .then(|| session.exec_history());
            {
                let tool_control = session.tools.control();
                if !crate::sim::mutated(crate::sim::Mutation::SamplingSteerPreemptsCell) {
                    preempt.mark_unchanged();
                }
                let fut = self.execute_model_tools(
                    &session.tools,
                    &mut session.conversation,
                    call_index,
                    code_calls,
                    history,
                    session.factory.profile().turn_id(),
                );
                let mut fut = std::pin::pin!(fut);
                loop {
                    nanocode_sync::select! {
                        outcome = &mut fut => { outcome?; break; }
                        changed = preempt.changed(), if instant_tool_steering => {
                            if changed.is_err() { break fut.await?; }
                            if steers.any(|s| s.delivery.get() == SteerDelivery::Pending)
                                && !crate::sim::mutated(crate::sim::Mutation::ToolSteerWaits)
                            {
                                tool_control.preempt_turn().await;
                            }
                        }
                    }
                }
            }
            self.prompt_cache.publish_live(None);
            if ending.requested()
                && pending_steers.is_empty()
                && !steers.any(|s| s.delivery.get() != SteerDelivery::Withdrawn)
            {
                info!(
                    target: "nanocode",
                    model_call_index = call_index,
                    "turn ended after its tool batch at its owner's request"
                );
                session.preserve_inherited_delta =
                    !crate::sim::mutated(crate::sim::Mutation::SubmitDropsPendingOutput);
                return Ok(String::new());
            }
            if let Some(notice) = self
                .x
                .deadline
                .as_ref()
                .and_then(nanocode_tool_host::deadline::Reminders::notice)
            {
                self.append_notice(&mut session.conversation, call_index, &notice)?;
            }
            self.maybe_compact(
                call_index,
                session,
                fork_snapshots,
                CompactionPhase::MidTurn,
            )
            .await?;
        }
    }

    async fn drain_steers(
        &mut self,
        conversation: &mut ConversationState,
        pending_steers: &mut VecDeque<QueuedSteer>,
        model_call_index: u32,
    ) -> Result<()> {
        if let Some(bound) = pending_steers.front().and_then(|s| s.model_call_index)
            && bound < model_call_index
        {
            return Err(NanocodeError::InvalidExecutionPolicy(format!(
                "retained steer was bound to model call {bound}, reached {model_call_index}"
            )));
        }
        while pending_steers.front().is_some_and(|s| {
            s.model_call_index == Some(model_call_index)
                || (s.model_call_index.is_none()
                    && s.accepted_after_model_call_index < model_call_index)
        }) {
            let steer = pending_steers
                .pop_front()
                .expect("eligible steering input disappeared");
            if !steer.delivery.consume().await {
                continue;
            }
            if steer.model_call_index.is_none()
                && let (Some(steps), Some(index)) = (&self.execution_steps, steer.durable_index)
            {
                steps.bind_steer(index, model_call_index).await?;
            }
            if trace_content_enabled()
                && let Ok(content) = serde_json::to_string(&steer.prompt)
            {
                info!(
                    target: "nanocode",
                    content_kind = "steer",
                    content = content.as_str(),
                    "turn content"
                );
            }
            if let Some(revision) = steer.prompt.instruction_revision() {
                self.x.instruction_revision = Some(revision);
            }
            let instruction_bytes = steer.prompt.text_bytes();
            self.append_user_prompt(conversation, &steer.prompt).await?;
            self.stats.steers += 1;
            let mut payload = json!({
                "steer_index": self.stats.steers,
                "instruction_bytes": instruction_bytes,
            });
            if let Some(id) = steer.message_id.as_deref() {
                payload["message_id"] = Value::String(id.to_owned());
            }
            self.events.emit(AgentEventKind::RunSteered, payload)?;
        }
        Ok(())
    }
}

enum FinishCheck {
    Due,
    Asked(Option<String>),
    Settled,
}

impl FinishCheck {
    fn answer(&mut self) -> Option<String> {
        match std::mem::replace(self, Self::Settled) {
            Self::Asked(message) => message,
            Self::Due => {
                *self = Self::Due;
                None
            }
            Self::Settled => None,
        }
    }
}

const fn resolve_commentary_end_turn(
    end_turn: Option<bool>,
    has_code_calls: bool,
    has_final_message: bool,
    has_commentary: bool,
    loops: &mut usize,
) -> Option<bool> {
    if !has_code_calls && !has_final_message && has_commentary {
        if *loops < 4 {
            *loops += 1;
            return Some(false);
        }
        return match end_turn {
            Some(false) => None,
            other => other,
        };
    }
    *loops = 0;
    end_turn
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commentary_only_loop_is_capped_at_four_and_resets_on_progress() {
        let mut loops = 0;
        for expected in 1..=4 {
            assert_eq!(
                resolve_commentary_end_turn(None, false, false, true, &mut loops),
                Some(false)
            );
            assert_eq!(loops, expected);
        }
        assert_eq!(
            resolve_commentary_end_turn(None, false, false, true, &mut loops),
            None
        );
        assert_eq!(
            resolve_commentary_end_turn(Some(false), false, false, true, &mut loops),
            None
        );
        assert_eq!(loops, 4);
        assert_eq!(
            resolve_commentary_end_turn(None, true, false, true, &mut loops),
            None
        );
        assert_eq!(loops, 0);
        assert_eq!(
            resolve_commentary_end_turn(None, false, false, true, &mut loops),
            Some(false)
        );
        assert_eq!(loops, 1);
    }
}
