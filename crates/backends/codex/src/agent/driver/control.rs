use super::super::turn::{ControlAction, PromptCommand};
use super::*;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};

type SharedShutdownResult = std::result::Result<(), Arc<NanocodeError>>;

#[derive(Default)]
struct ShutdownState {
    requested: AtomicBool,
    done: nanocode_sync::Signal,
    outcome: nanocode_sync::SwapOption<SharedShutdownResult>,
}

impl ShutdownState {
    async fn outcome(&self) -> SharedShutdownResult {
        self.done.wait().await;
        self.outcome.load_full().map_or_else(
            || Err(Arc::new(NanocodeError::AgentStopped)),
            |outcome| SharedShutdownResult::clone(&outcome),
        )
    }
}

#[derive(Clone, Default)]
pub(in crate::agent) struct DriverShutdown {
    state: Arc<ShutdownState>,
    execution_policy_owned: Arc<AtomicBool>,
}

impl DriverShutdown {
    pub(in crate::agent) fn is_running(&self) -> bool {
        !self.state.requested.load(Ordering::Acquire) && self.state.outcome.load().is_none()
    }

    pub(in crate::agent) fn set_execution_policy_owned(&self, owned: bool) {
        self.execution_policy_owned.store(owned, Ordering::Release);
    }

    pub(in crate::agent) fn request(&self) -> bool {
        !self.state.requested.swap(true, Ordering::AcqRel) && self.state.outcome.load().is_none()
    }

    pub(in crate::agent) async fn outcome(&self) -> SharedShutdownResult {
        self.state.outcome().await
    }

    pub(in crate::agent) fn complete(&self, outcome: Result<()>) {
        self.state
            .outcome
            .store(Some(Arc::new(outcome.map_err(Arc::new))));
        self.state.done.fire();
    }

    pub(in crate::agent) async fn stopped_error(&self) -> NanocodeError {
        let error = match self.state.outcome().await {
            Err(error)
                if matches!(
                    error.execution_policy_disposition(),
                    Some(crate::ExecutionPolicyDisposition::Reopen)
                ) =>
            {
                NanocodeError::Shutdown(error)
            }
            Ok(()) | Err(_) => NanocodeError::AgentStopped,
        };
        if matches!(error, NanocodeError::AgentStopped)
            && self.execution_policy_owned.load(Ordering::Acquire)
        {
            NanocodeError::ExecutionPolicyOwnerStopped
        } else {
            error
        }
    }
}

pub(super) fn queued_execution_operation(
    queued_turns: &VecDeque<QueuedTurn>,
    target: TurnKey,
) -> Option<(Option<ExecutionOperation>, Prompt)> {
    queued_turns.iter().find_map(|q| {
        (matches!(q.state, QueuedState::Pending) && q.turn.key == target)
            .then(|| (q.turn.execution_operation.clone(), q.turn.prompt.clone()))
    })
}

pub(super) fn queue_turn(
    mut turn: PromptCommand,
    default_thinking: Thinking,
    default_service_tier: ServiceTier,
) -> QueuedTurn {
    turn.thinking.get_or_insert(default_thinking);
    turn.service_tier.get_or_insert(default_service_tier);
    let state = if turn.cancel_on_admission {
        turn.carried_steers.clear();
        QueuedState::Cancelled { committed: false }
    } else {
        QueuedState::Pending
    };
    QueuedTurn { turn, state }
}

pub(super) fn cancel_queued_turn(
    queued_turns: &mut VecDeque<QueuedTurn>,
    target: TurnKey,
    committed: bool,
) -> bool {
    let Some(queued) = queued_turns
        .iter_mut()
        .find(|q| matches!(q.state, QueuedState::Pending) && q.turn.key == target)
    else {
        return false;
    };
    queued.turn.carried_steers.clear();
    queued.state = QueuedState::Cancelled { committed };
    true
}

pub(super) fn stop_queued_turns(queued_turns: &mut VecDeque<QueuedTurn>) {
    for queued in queued_turns.iter_mut() {
        if matches!(queued.state, QueuedState::Pending) {
            queued.turn.carried_steers.clear();
            queued.state = match &queued.turn.execution_operation {
                Some(op) if op.survives_shutdown() => {
                    queued.turn.parent = None;
                    QueuedState::Stopped {
                        operation_id: op.id().to_owned(),
                    }
                }
                _ => QueuedState::Cancelled { committed: false },
            };
        }
    }
}

pub(super) async fn begin_shutdown(
    commands: &mut mpsc::Receiver<Command>,
    queued_turns: &mut VecDeque<QueuedTurn>,
    default_thinking: Thinking,
    default_service_tier: ServiceTier,
) {
    commands.close();
    while let Some(command) = commands.recv().await {
        match command {
            Command::Prompt {
                accepted: Some(accepted),
                ..
            } => drop(accepted.send(Err(NanocodeError::AgentStopped))),
            Command::Prompt {
                turn,
                accepted: None,
            } => queued_turns.push_back(queue_turn(*turn, default_thinking, default_service_tier)),
            Command::RoutePrompt { route_result, .. } => {
                drop(route_result.send(Err(NanocodeError::AgentStopped)));
            }
            Command::Control { result, .. } => drop(result.send(Err(NanocodeError::AgentStopped))),
            Command::WithdrawSteer { result, .. } => {
                drop(result.send(Err(NanocodeError::AgentStopped)));
            }
            Command::ChildSnapshot { result } => {
                drop(result.send(Err(NanocodeError::AgentStopped)));
            }
            Command::Fork { result, .. } | Command::Spawn { result, .. } => {
                drop(result.send(Err(NanocodeError::AgentStopped)));
            }
            Command::SpawnBatch { result, .. } => {
                drop(result.send(Err(NanocodeError::AgentStopped)));
            }
            Command::AppendDeveloperMessage { result, .. } => {
                result.fail(NanocodeError::AgentStopped);
            }
            Command::Context { result } => drop(result.send(Err(NanocodeError::AgentStopped))),
            Command::SideQuestion { result, .. } => {
                drop(result.send(Err(NanocodeError::AgentStopped)));
            }
            Command::GenerateTitle { result, .. } => {
                drop(result.send(Err(NanocodeError::AgentStopped)));
            }
            Command::Shutdown => {}
        }
    }
    stop_queued_turns(queued_turns);
}

fn spawn_background(label: &'static str, task: impl Future<Output = ()> + AgentSend + 'static) {
    if let Err(error) = super::super::executor::spawn_driver(Box::pin(task)) {
        nanocode_trace::warn!(target: "nanocode", %error, "{label} could not start");
    }
}

#[derive(Clone, Copy)]
pub(super) struct TurnDefaults {
    pub(super) model: Model,
    pub(super) thinking: Thinking,
    pub(super) service_tier: ServiceTier,
}

impl TurnDefaults {
    pub(super) fn latest_request(self, prompt_cache: &ModelPromptCache) -> Self {
        let (thinking, service_tier) = prompt_cache
            .request()
            .unwrap_or((self.thinking, self.service_tier));
        Self {
            thinking,
            service_tier,
            ..self
        }
    }
}

pub(super) fn handle_idle_command(
    command: Command,
    latest: Option<&Arc<CommittedSession>>,
    spawner: &BranchSpawner,
    defaults: TurnDefaults,
    session_id: &str,
    workspace: Option<Arc<str>>,
    execution: &Execution,
) {
    let facts_store = || execution.policy().and_then(|p| p.facts_store());
    match command {
        Command::ChildSnapshot { result } => {
            drop(result.send(Ok(ChildState {
                session_id: session_id.to_owned(),
                model: defaults.model,
                thinking: defaults.thinking,
                reasoning_mode: spawner.config.reasoning_mode,
                service_tier: defaults.service_tier,
                stateless_http: is_stateless_http(&spawner.config),
                conversation: latest.map(|checkpoint| checkpoint.snapshot()),
                lineage: spawner.lineage.clone(),
                conversation_id: Arc::clone(&spawner.lineage_id),
            })));
        }
        Command::Fork {
            origin,
            point,
            session_id: child_session_id,
            policy,
            result,
        } => {
            if let Some(store) = facts_store().filter(|_| policy.is_none()) {
                match spawner.facts_fork(point, latest, session_id, defaults, origin) {
                    Ok((fork, workspace, initial)) => {
                        spawn_background("facts-only fork", async move {
                            drop(
                                result.send(
                                    fork.spawn_facts_fork(
                                        store,
                                        child_session_id,
                                        workspace,
                                        initial,
                                        origin,
                                    )
                                    .await,
                                ),
                            );
                        });
                    }
                    Err(error) => drop(result.send(Err(error))),
                }
                return;
            }
            drop(result.send(spawner.spawn_fork(
                point,
                latest,
                session_id,
                defaults,
                origin,
                child_session_id,
                policy,
            )));
        }
        Command::Spawn {
            restore,
            options,
            host_context,
            result,
        } => {
            let stateless_http = options.stateless_http;
            let child = options.session_id.clone();
            let facts = facts_store().filter(|_| restore.is_none());
            let settings = resolve_spawn_options(&options, defaults);
            let inherited_host = host_context
                .clone()
                .or_else(|| spawner.codex.host_context.clone());
            if let Some(store) = facts {
                match settings.and_then(|(child_defaults, reasoning_mode)| {
                    spawner.clean_child(
                        session_id,
                        child_defaults,
                        reasoning_mode,
                        stateless_http,
                        inherited_host,
                        execution,
                        child.as_deref(),
                    )
                }) {
                    Ok((child, child_session_id)) => {
                        spawn_background("facts-only child", async move {
                            drop(
                                result.send(
                                    child.spawn_facts(store, child_session_id, workspace).await,
                                ),
                            );
                        });
                    }
                    Err(error) => drop(result.send(Err(error))),
                }
                return;
            }
            let outcome = settings.and_then(|(child_defaults, reasoning_mode)| {
                if let Some(snapshot) = restore {
                    return spawner.restore_child(
                        *snapshot,
                        workspace,
                        session_id,
                        host_context,
                        execution,
                    );
                }
                spawner.spawn_clean(
                    workspace,
                    session_id,
                    child_defaults,
                    reasoning_mode,
                    stateless_http,
                    inherited_host,
                    execution,
                    child.as_deref(),
                )
            });
            drop(result.send(outcome));
        }
        Command::SpawnBatch {
            count,
            observer,
            host_context,
            result,
        } => {
            if let Some(store) = facts_store()
                .filter(|_| !crate::sim::mutated(crate::sim::Mutation::FactsBatchInMemory))
            {
                let host_context = host_context.or_else(|| spawner.codex.host_context.clone());
                let children = (0..count)
                    .map(|_| {
                        spawner.clean_child(
                            session_id,
                            defaults,
                            ReasoningMode::Standard,
                            false,
                            host_context.clone(),
                            execution,
                            None,
                        )
                    })
                    .collect::<Result<Vec<_>>>();
                match children {
                    Ok(children) => spawn_background("facts-only children", async move {
                        let mut spawned = Vec::with_capacity(children.len());
                        for (child, child_id) in children {
                            match child
                                .spawn_facts(store.clone(), child_id, workspace.clone())
                                .await
                            {
                                Ok(agent) => spawned.push(agent),
                                Err(error) => {
                                    drop(result.send(Err(error)));
                                    return;
                                }
                            }
                        }
                        if let Some(observer) = observer {
                            for (child, _) in &spawned {
                                observer(child.session_id());
                            }
                        }
                        drop(result.send(Ok(spawned)));
                    }),
                    Err(error) => drop(result.send(Err(error))),
                }
                return;
            }
            drop(result.send(spawner.spawn_clean_many(
                workspace,
                session_id,
                defaults,
                count,
                observer.as_deref(),
                host_context,
                execution,
            )));
        }
        Command::SideQuestion { question, result } => {
            let Some(latest) = latest.cloned() else {
                drop(result.send(Err(NanocodeError::InvalidRequest(
                    "a side question requires a completed turn".to_owned(),
                ))));
                return;
            };
            let config = Arc::clone(&spawner.config);
            let images = spawner.codex.images.clone();
            let service = (spawner.service_factory)(Arc::clone(&config));
            let thread_id = session_id.to_owned();
            let origin = crate::client::transport::layer::origin::Origin {
                context: spawner.codex.host_context.clone(),
                session: Some(Arc::from(session_id)),
            };
            spawn_background(
                "side question",
                origin.scope(async move {
                    let outcome = latest
                        .model()
                        .side_question(
                            &config,
                            &images,
                            service,
                            defaults.model,
                            defaults.thinking,
                            defaults.service_tier,
                            &thread_id,
                            &question,
                        )
                        .await;
                    drop(result.send(outcome));
                }),
            );
        }
        Command::GenerateTitle {
            content,
            model,
            thinking,
            result,
        } => {
            let config = ModelConfig::clone(&spawner.config);
            let service_factory = spawner.service_factory.clone();
            let provider_session_id = Arc::clone(&spawner.provider_session_id);
            let origin = crate::client::transport::layer::origin::Origin {
                context: spawner.codex.host_context.clone(),
                session: Some(Arc::from(session_id)),
            };
            spawn_background(
                "session title",
                origin.scope(async move {
                    let outcome = crate::model::run::generate_title(
                        config,
                        &*service_factory,
                        &provider_session_id,
                        model,
                        thinking,
                        &content,
                    )
                    .await;
                    drop(result.send(outcome));
                }),
            );
        }
        Command::WithdrawSteer { result, .. } => drop(result.send(Ok(false))),
        Command::RoutePrompt { route_result, .. } => {
            drop(route_result.send(Err(NanocodeError::AgentStopped)));
        }
        Command::Control { action, result } => {
            let outcome = match action {
                ControlAction::Steer { .. } => Err(NanocodeError::TurnNotSteerable),
                ControlAction::Cancel(_) | ControlAction::CancelActive => {
                    Err(NanocodeError::TurnNotCancellable)
                }
                ControlAction::SetModel(_) => Err(model_change_locked()),
                ControlAction::Compact { .. } => Err(NanocodeError::AgentStopped),
                ControlAction::SetThinking(_)
                | ControlAction::SetAutoCompactTokenLimit(_)
                | ControlAction::SetCompactionThinking(_)
                | ControlAction::SetServiceTier(_)
                | ControlAction::Preconnect => Ok(()),
            };
            drop(result.send(outcome));
        }
        Command::AppendDeveloperMessage { result, .. } => result.fail(NanocodeError::AgentStopped),
        Command::Context { result } => drop(result.send(super::agent_session_context(
            latest.map(AsRef::as_ref),
            workspace.as_deref(),
            &spawner.context_source,
        ))),
        Command::Shutdown | Command::Prompt { .. } => {}
    }
}

fn resolve_spawn_options(
    options: &SpawnOptions,
    defaults: TurnDefaults,
) -> Result<(TurnDefaults, ReasoningMode)> {
    options.validate_harness()?;
    if options
        .selected_family()
        .is_some_and(|family| family != crate::HarnessFamily::Codex)
    {
        return Err(NanocodeError::InvalidRequest(
            "selected harness requires a configured child factory".into(),
        ));
    }
    let resolved = options.clone().resolve(
        crate::ModelSelection::Codex(defaults.model),
        defaults.thinking,
    )?;
    let Some(model) = resolved.selected_harness_model().and_then(|m| m.as_codex()) else {
        return Err(NanocodeError::InvalidRequest(
            "selected harness requires a configured child factory".into(),
        ));
    };
    let thinking = resolved.thinking.unwrap_or(defaults.thinking);
    let reasoning_mode = crate::ModelSelection::Codex(model)
        .capabilities(crate::ModelTransport::Native)
        .normalize_reasoning_mode(resolved.selected_reasoning_mode().unwrap_or_default());
    validate_model_thinking(model, thinking)?;
    Ok((
        TurnDefaults {
            model,
            thinking,
            service_tier: defaults.service_tier,
        },
        reasoning_mode,
    ))
}

pub(super) fn model_change_locked() -> NanocodeError {
    NanocodeError::InvalidRequest(
        "the model is fixed for this thread; start a new thread to use another model".to_owned(),
    )
}
