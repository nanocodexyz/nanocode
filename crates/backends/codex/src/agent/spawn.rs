use super::*;

fn path_to_utf8(path: PathBuf) -> Result<Arc<str>> {
    path.into_os_string()
        .into_string()
        .map(Arc::<str>::from)
        .map_err(|path| NanocodeError::WorkspaceNotUtf8 {
            path: PathBuf::from(path),
        })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_agent(
    mut config: Arc<ModelConfig>,
    tools: ToolsConfiguration,
    workspace: Option<PathBuf>,
    session_id: Option<SessionId>,
    prompt_cache: PromptCacheConfig,
    codex: CodexCompatibility,
    resume: Option<SessionSnapshot>,
    lineage: Option<Lineage>,
    service_factory: ServiceFactory,
) -> Result<(Agent, AgentEvents)> {
    #[cfg(not(target_family = "wasm"))]
    crate::client::transport::install_default_rustls_crypto_provider();
    let session_id = session_id.unwrap_or_default();
    let session_id_text = session_id.to_string();
    let context_source =
        nanocode_trace::info_span!("codex.session.context").in_scope(|| codex.context.build());
    let PromptCacheConfig { key, shared } = prompt_cache;
    let is_resume = resume.is_some()
        || lineage
            .as_ref()
            .is_some_and(|l| !matches!(l.origin, crate::Origin::Root));
    let mutated_prefix = crate::sim::mutated(crate::sim::Mutation::SharedPrefixCacheKey);
    let (lineage_id, prompt_cache_key, prompt_cache_key_mode, initial_resume) =
        if let Some(snapshot) = resume {
            let resume = snapshot.into_resume()?;
            let lineage_id = Arc::clone(&resume.lineage_id);
            let restored_key = Arc::clone(&resume.prompt_cache_key);
            Arc::make_mut(&mut config).retarget(resume.model);
            validate_model_thinking(config.model, config.thinking)?;
            validate_model_reasoning_mode(config.model, config.reasoning_mode)?;
            if let Some(maximum) = resume.model.context_window_limit()
                && config.context_window_tokens > maximum
            {
                Arc::make_mut(&mut config).context_window_tokens = maximum;
            }
            if key.explicit().is_some_and(|k| k != restored_key.as_ref()) {
                return Err(NanocodeError::InvalidCheckpoint(
                    "configured prompt cache key does not match the resumed session".to_owned(),
                ));
            }
            let mode = if mutated_prefix {
                PromptCacheKeyMode::Prefix
            } else {
                match key {
                    PromptCacheKey::Explicit(_) => PromptCacheKeyMode::Explicit,
                    PromptCacheKey::Prefix => PromptCacheKeyMode::Prefix,
                    PromptCacheKey::PerSession | PromptCacheKey::Default(_) => {
                        if crate::prompt_cache::is_prefix_key(&restored_key) {
                            PromptCacheKeyMode::Prefix
                        } else if restored_key.as_ref() != lineage_id.as_ref() {
                            PromptCacheKeyMode::Explicit
                        } else {
                            PromptCacheKeyMode::PerSession
                        }
                    }
                }
            };
            (
                lineage_id,
                Some(restored_key),
                mode,
                Some(InitialResume::from_resume(resume)),
            )
        } else {
            let (cache_key, mode) = if mutated_prefix {
                (None, PromptCacheKeyMode::Prefix)
            } else {
                match key {
                    PromptCacheKey::Explicit(k) => {
                        (Some(Arc::from(k)), PromptCacheKeyMode::Explicit)
                    }
                    PromptCacheKey::Default(k) => {
                        (Some(Arc::from(k)), PromptCacheKeyMode::PerSession)
                    }
                    PromptCacheKey::PerSession => (
                        Some(Arc::from(session_id_text.as_str())),
                        PromptCacheKeyMode::PerSession,
                    ),
                    PromptCacheKey::Prefix => (None, PromptCacheKeyMode::Prefix),
                }
            };
            (
                Arc::<str>::from(session_id_text.as_str()),
                cache_key,
                mode,
                None,
            )
        };
    let configured_workspace = workspace.map(path_to_utf8).transpose()?;
    let workspace = if let Some(initial) = initial_resume.as_ref() {
        let restored = context_source.resolve_workspace(Some(initial.workspace()))?;
        if restored != initial.workspace() {
            return Err(NanocodeError::InvalidCheckpoint(
                "workspace no longer resolves to the stored location".to_owned(),
            ));
        }
        if let Some(configured) = configured_workspace
            && context_source.execution_environment().is_none()
        {
            let requested = context_source.resolve_workspace(Some(&configured))?;
            if requested != restored {
                return Err(NanocodeError::WorkspaceChanged {
                    current: restored,
                    requested,
                });
            }
        }
        Some(Arc::<str>::from(restored))
    } else {
        Some(Arc::<str>::from(
            context_source.resolve_workspace(configured_workspace.as_deref())?,
        ))
    };
    let service = nanocode_trace::info_span!("codex.session.service")
        .in_scope(|| service_factory(Arc::clone(&config)));
    let provider_session_id = Arc::clone(&lineage_id);
    spawn_agent_driver(
        BranchSpawner {
            config,
            tools,
            codex,
            lineage_id,
            provider_session_id,
            prompt_cache_key,
            prompt_cache_key_mode,
            shared_prompt_cache: shared,
            context_source,
            lineage: lineage.unwrap_or_else(|| Lineage::root(session_id_text.as_str())),
            restored_snapshot: None,
            service_factory,
        },
        session_id,
        workspace,
        service,
        initial_resume,
        if is_resume {
            crate::session::SessionStart::Resume
        } else {
            crate::session::SessionStart::New(crate::Origin::Root)
        },
    )
}

pub(super) fn spawn_agent_driver(
    mut spawner: BranchSpawner,
    session_id: SessionId,
    workspace: Option<Arc<str>>,
    service: ResponsesClientBox,
    initial_resume: Option<InitialResume>,
    start: crate::session::SessionStart,
) -> Result<(Agent, AgentEvents)> {
    let session_id_text = session_id.to_string();
    if let Some(factory) = &spawner.codex.spawn_factory
        && let Some(directory) = factory.working_directory(&session_id_text)?
    {
        spawner.context_source.place(path_to_utf8(directory)?);
    }
    let origin = AgentOrigin {
        start,
        lineage: spawner.lineage.clone(),
    };
    let (commands, receiver) = mpsc::channel(COMMAND_CAPACITY);
    let shutdown = DriverShutdown::default();
    let mut child_handle = AgentHandle::new(
        Arc::<str>::from(session_id_text.as_str()),
        crate::ModelSelection::Codex(spawner.config.model),
        Arc::new(super::handle::OpenAiAgentFactory {
            commands: commands.downgrade(),
            shutdown: shutdown.clone(),
            conversation_id: Arc::clone(&spawner.lineage_id),
        }),
    )
    .with_root_session_id(origin.lineage.root_session_id.as_str())
    .with_origin(origin.lineage.origin)
    .with_child_journal(spawner.codex.child_journal.clone());
    if let Some(factory) = &spawner.codex.spawn_factory {
        child_handle = child_handle.with_spawn_factory(factory.clone());
    }
    let tools = nanocode_trace::info_span!("codex.session.tools").in_scope(|| {
        spawner
            .tools
            .materialize(child_handle.clone())
            .map(|tools| {
                tools
                    .for_session(&child_handle.session_environment())
                    .for_backend(child_handle.session_id(), "codex")
            })
    })?;
    if tools.exposure() == nanocode_tool_host::ToolExposure::Hidden {
        return Err(NanocodeError::InvalidRequest(
            "Nanocode agents require Code Mode or direct tool exposure".to_owned(),
        ));
    }
    let execution = spawner.codex.execution.start()?;
    let (runtime, event_stream) = BackendRuntime::new(session_id_text.clone());
    let runtime = runtime.with_lineage(origin.lineage.clone());
    let events = EventSink::from_publisher(runtime.events());
    shutdown.set_execution_policy_owned(execution.policy().is_some());
    let initial_model = initial_resume
        .map(|initial| match initial {
            InitialResume::Exact(checkpoint) => prepare_resumed_checkpoint(
                *checkpoint,
                &spawner.config,
                &tools,
                &session_id_text,
                spawner.context_source.clone(),
            ),
            InitialResume::History(resume) => prepare_history_checkpoint(
                *resume,
                &spawner.config,
                &tools,
                &session_id_text,
                spawner.context_source.clone(),
            ),
        })
        .transpose()?;
    let transport_stats = Arc::new(TransportStats::default());
    let checkpoints = Arc::new(CheckpointSource::new(
        Arc::from(session_id_text.as_str()),
        origin.lineage.clone(),
        Arc::clone(&spawner.lineage_id),
        is_stateless_http(&spawner.config),
        spawner.config.reasoning_mode,
    ));
    let (initial_persisted, initial_ready) = oneshot::channel();
    let ending_turn = Arc::new(nanocode_sync::Atom::new(None));
    let agent = runtime.bind(LocalLifecycle {
        child_handle,
        commands,
        execution: execution.clone(),
        shutdown: shutdown.clone(),
        checkpoints: Arc::clone(&checkpoints),
        initial_ready: Arc::new(nanocode_sync::Slot::new(Some(initial_ready))),
        images: spawner.codex.images.clone(),
        ending_turn: Arc::clone(&ending_turn),
    });
    tools.start_providers();
    let driver = Box::new(AgentDriver::new(
        receiver,
        events,
        transport_stats,
        tools,
        workspace,
        spawner,
        origin,
        checkpoints,
        execution.clone(),
        ending_turn,
    ));
    spawn_driver(Box::pin(async move {
        let outcome = driver
            .run(service, initial_model, initial_persisted)
            .await
            .and(execution.shutdown().await);
        if let Err(error) = &outcome {
            nanocode_trace::error!(
                target: "nanocode",
                error = %error,
                "agent driver stopped with an error"
            );
        }
        shutdown.complete(outcome);
    }))?;
    Ok((agent, event_stream))
}

pub(super) fn validate(config: &ModelConfig, prompt_cache_key: Option<&str>) -> Result<()> {
    config
        .auth
        .validate()
        .map_err(|error| NanocodeError::InvalidRequest(error.to_string()))?;
    let checks = [
        (
            config.context_window_tokens == 0,
            "model context window must be greater than zero",
        ),
        (
            matches!(config.responses_transport, ResponsesTransport::WebSocket)
                && config.websocket_url.trim().is_empty(),
            "Responses WebSocket URL must not be empty",
        ),
        (
            matches!(config.responses_transport, ResponsesTransport::Https)
                && config.api_base_url.trim().is_empty(),
            "OpenAI API base URL must not be empty",
        ),
        (
            config.auth.mode() == OpenAiAuthMode::ChatGpt && config.store_responses,
            "ChatGPT subscription authentication does not support store: true",
        ),
        (
            matches!(config.responses_transport, ResponsesTransport::Https)
                && !config.store_responses
                && matches!(config.responses_history, ResponsesHistory::Incremental),
            "HTTPS with store: false requires full client-history replay",
        ),
        (
            prompt_cache_key.is_some_and(|k| k.trim().is_empty()),
            "prompt_cache_key must not be empty",
        ),
    ];
    for (failed, message) in checks {
        if failed {
            return Err(NanocodeError::InvalidRequest(message.to_owned()));
        }
    }
    Ok(())
}

pub(super) fn validate_model_thinking(model: Model, thinking: Thinking) -> Result<()> {
    crate::ModelSelection::Codex(model)
        .capabilities(crate::ModelTransport::Native)
        .check_thinking(thinking)
}

pub(super) fn validate_model_reasoning_mode(
    model: Model,
    reasoning_mode: ReasoningMode,
) -> Result<()> {
    crate::ModelSelection::Codex(model)
        .capabilities(crate::ModelTransport::Native)
        .check_reasoning_mode(reasoning_mode)
}
