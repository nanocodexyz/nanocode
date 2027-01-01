use super::*;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(in crate::agent) enum PromptCacheKeyMode {
    Prefix,
    PerSession,
    Explicit,
}

#[derive(Clone)]
pub(in crate::agent) struct BranchSpawner {
    pub(in crate::agent) config: Arc<ModelConfig>,
    pub(in crate::agent) tools: ToolsConfiguration,
    pub(in crate::agent) codex: CodexCompatibility,
    pub(in crate::agent) lineage_id: Arc<str>,
    pub(in crate::agent) provider_session_id: Arc<str>,
    pub(in crate::agent) prompt_cache_key: Option<Arc<str>>,
    pub(in crate::agent) prompt_cache_key_mode: PromptCacheKeyMode,
    pub(in crate::agent) shared_prompt_cache: Option<SharedPromptCache>,
    pub(in crate::agent) context_source: ContextSource,
    pub(in crate::agent) lineage: Lineage,
    pub(in crate::agent) restored_snapshot: Option<SessionSnapshot>,
    pub(in crate::agent) service_factory: ServiceFactory,
}

#[derive(Clone)]
pub(in crate::agent) struct AgentOrigin {
    pub(in crate::agent) start: crate::session::SessionStart,
    pub(in crate::agent) lineage: Lineage,
}

impl AgentOrigin {
    pub(in crate::agent) const fn kind(&self) -> &'static str {
        self.start.kind()
    }

    pub(in crate::agent) const fn depth(&self) -> u32 {
        self.lineage.depth
    }

    pub(in crate::agent) fn parent_session_id(&self) -> Option<&str> {
        self.lineage.parent_session_id.as_deref()
    }
}

fn retarget_model_prompt(config: &mut ModelConfig, model: Model) {
    config.retarget(model);
    if let Some((_, instructions)) = config
        .model_system_prompts
        .iter()
        .find(|(configured, _)| *configured == model)
    {
        config.system_prompt = Some(Arc::clone(instructions));
    }
}

fn ensure_workspace(source: &ContextSource, workspace: &str, message: &str) -> Result<()> {
    if source.resolve_workspace(Some(workspace))? != workspace {
        return Err(NanocodeError::InvalidCheckpoint(message.to_owned()));
    }
    Ok(())
}

impl BranchSpawner {
    fn for_new_thread(
        &self,
        operation: &'static str,
        branch_policy: Option<Arc<dyn execution::ExecutionPolicy>>,
    ) -> Result<Self> {
        let execution = self.codex.execution.for_new_thread(
            operation,
            branch_policy,
            self.codex.child_journal.is_some(),
        )?;
        Ok(self.with_execution(execution))
    }

    fn with_execution(&self, execution: ExecutionConfig) -> Self {
        let mut next = self.clone();
        next.codex.child_journal = None;
        next.codex.before_compaction = None;
        next.codex.after_compaction = None;
        next.codex.before_tool_call = None;
        next.codex.execution = execution;
        next.codex.initial_developer_messages.clear();
        next.restored_snapshot = None;
        next
    }

    fn explicit_cache_key(&self) -> Option<String> {
        (self.prompt_cache_key_mode == PromptCacheKeyMode::Explicit)
            .then_some(self.prompt_cache_key.as_deref())
            .flatten()
            .map(str::to_owned)
    }

    fn launch(
        self,
        session_id: SessionId,
        workspace: Option<Arc<str>>,
        initial: Option<InitialResume>,
        start: crate::session::SessionStart,
    ) -> Result<(Agent, AgentEvents)> {
        let service = (self.service_factory)(Arc::clone(&self.config));
        spawn_agent_driver(self, session_id, workspace, service, initial, start)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_fork(
        &self,
        point: ForkFrom,
        latest: Option<&Arc<CommittedSession>>,
        parent_session_id: &str,
        defaults: TurnDefaults,
        origin: crate::Origin,
        session_id: SessionId,
        branch_policy: Option<Arc<dyn execution::ExecutionPolicy>>,
    ) -> Result<(Agent, AgentEvents)> {
        let execution = self.codex.execution.for_new_thread(
            "fork",
            branch_policy,
            self.codex.child_journal.is_some(),
        )?;
        let (spawner, workspace, initial) = self.fork_parts(
            point,
            latest,
            parent_session_id,
            defaults,
            origin,
            execution,
        )?;
        spawner.launch(
            session_id,
            Some(workspace),
            Some(initial),
            crate::session::SessionStart::New(origin),
        )
    }

    pub(super) fn facts_fork(
        &self,
        point: ForkFrom,
        latest: Option<&Arc<CommittedSession>>,
        parent_session_id: &str,
        defaults: TurnDefaults,
        origin: crate::Origin,
    ) -> Result<(Self, Arc<str>, InitialResume)> {
        self.fork_parts(
            point,
            latest,
            parent_session_id,
            defaults,
            origin,
            self.codex.execution.for_facts_child(),
        )
    }

    fn facts_record(
        &self,
        session_id: &SessionId,
        workspace: Option<&str>,
    ) -> Option<nanocode_durability::SessionRecord> {
        if crate::sim::mutated(crate::sim::Mutation::FactsChildUnrecorded) {
            return None;
        }
        Some(
            nanocode_durability::SessionRecord::root(
                session_id.to_string(),
                crate::ModelSelection::Codex(self.config.model),
                workspace.filter(|w| !w.is_empty()).map(PathBuf::from),
            )
            .with_lineage(self.lineage.clone()),
        )
    }

    pub(super) async fn spawn_facts_fork(
        mut self,
        mut store: nanocode_durability::SharedStore,
        session_id: SessionId,
        mut workspace: Arc<str>,
        mut initial: InitialResume,
        origin: crate::Origin,
    ) -> Result<(Agent, AgentEvents)> {
        if !crate::sim::mutated(crate::sim::Mutation::FactsForkInMemory) {
            let record = self.facts_record(&session_id, Some(&workspace));
            let id = session_id.to_string();
            let (mut opened, journal) = crate::durability::open_child(
                store.clone(),
                id.clone(),
                record,
                self.explicit_cache_key(),
                crate::durability::InitialFacts::InheritedHistory,
            )
            .await?;
            if let Some(snapshot) = opened.snapshot.take()
                && !crate::sim::mutated(crate::sim::Mutation::FactsForkOverHistory)
            {
                if opened.has_started || !self.recorded_fork(&mut store, &id).await? {
                    return Err(NanocodeError::InvalidCheckpoint(
                        "a fork opened on a session that already holds history".into(),
                    ));
                }
                initial = self.restore_facts_child(&opened, snapshot)?;
                workspace = Arc::from(initial.workspace());
            }
            self.codex.child_journal = Some(journal);
            self.codex.execution.set_policy(opened.policy);
        }
        self.launch(
            session_id,
            Some(workspace),
            Some(initial),
            crate::session::SessionStart::New(origin),
        )
    }

    async fn recorded_fork(
        &self,
        store: &mut nanocode_durability::SharedStore,
        id: &str,
    ) -> Result<bool> {
        use nanocode_durability::StateStore;
        let Some(summary) = store
            .read_summary(id)
            .await
            .map_err(nanocode_durability::agent_store_error)?
        else {
            return Ok(false);
        };
        let record: nanocode_durability::SessionRecord = serde_json::from_str(&summary.value)
            .map_err(|error| {
                NanocodeError::InvalidCheckpoint(format!("invalid fork record: {error}"))
            })?;
        Ok(record.session_id == id && record.lineage == self.lineage)
    }

    fn fork_parts(
        &self,
        point: ForkFrom,
        latest: Option<&Arc<CommittedSession>>,
        parent_session_id: &str,
        defaults: TurnDefaults,
        origin: crate::Origin,
        execution: ExecutionConfig,
    ) -> Result<(Self, Arc<str>, InitialResume)> {
        let mut spawner = self.with_execution(execution);
        spawner.context_source = spawner.codex.context.build();
        let (workspace, initial) = match point {
            ForkFrom::Latest => {
                let checkpoint = latest.ok_or(NanocodeError::ForkBeforeCompletedTurn)?;
                (
                    Arc::<str>::from(checkpoint.model().workspace()),
                    InitialResume::Exact(Box::new(checkpoint.model().clone())),
                )
            }
            ForkFrom::Live(checkpoint) => (
                Arc::<str>::from(checkpoint.model().workspace()),
                InitialResume::Exact(Box::new(checkpoint.model().clone())),
            ),
            ForkFrom::Snapshot(snapshot) => {
                spawner.restored_snapshot = Some((*snapshot).clone());
                let resume = snapshot.into_resume()?;
                ensure_workspace(
                    &spawner.context_source,
                    &resume.workspace,
                    "fork workspace no longer resolves to the stored location",
                )?;
                spawner.prompt_cache_key = Some(Arc::clone(&resume.prompt_cache_key));
                (
                    Arc::<str>::from(resume.workspace.as_str()),
                    InitialResume::from_resume(resume),
                )
            }
        };
        let mut config = (*spawner.config).clone();
        config.retarget(defaults.model);
        config.thinking = defaults.thinking;
        config.service_tier = defaults.service_tier;
        spawner.config = Arc::new(config);
        spawner.lineage = Lineage::child_of(&self.lineage, parent_session_id, origin);
        Ok((spawner, workspace, initial))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_clean(
        &self,
        workspace: Option<Arc<str>>,
        parent_session_id: &str,
        defaults: TurnDefaults,
        reasoning_mode: ReasoningMode,
        stateless_http: bool,
        host_context: Option<Arc<str>>,
        parent: &execution::Execution,
        child: Option<&str>,
    ) -> Result<(Agent, AgentEvents)> {
        let (spawner, session_id) = self.clean_child(
            parent_session_id,
            defaults,
            reasoning_mode,
            stateless_http,
            host_context,
            parent,
            child,
        )?;
        spawner.launch(
            session_id,
            workspace,
            None,
            crate::session::SessionStart::New(crate::Origin::Subagent),
        )
    }

    pub(super) async fn spawn_facts(
        mut self,
        store: nanocode_durability::SharedStore,
        session_id: SessionId,
        workspace: Option<Arc<str>>,
    ) -> Result<(Agent, AgentEvents)> {
        let record = self.facts_record(&session_id, workspace.as_deref());
        let (mut opened, journal) = crate::durability::open_child(
            store,
            session_id.to_string(),
            record,
            self.explicit_cache_key(),
            crate::durability::InitialFacts::Template,
        )
        .await?;
        let (workspace, initial, start) = match opened.snapshot.take() {
            Some(snapshot) => {
                let initial = self.restore_facts_child(&opened, snapshot)?;
                (
                    Some(Arc::from(initial.workspace())),
                    Some(initial),
                    crate::session::SessionStart::Restore,
                )
            }
            None => (
                workspace,
                None,
                crate::session::SessionStart::New(crate::Origin::Subagent),
            ),
        };
        self.codex.child_journal = Some(journal);
        self.codex.execution.set_policy(opened.policy);
        self.launch(session_id, workspace, initial, start)
    }

    fn restore_facts_child(
        &mut self,
        opened: &crate::durability::FactsOpened,
        snapshot: SessionSnapshot,
    ) -> Result<InitialResume> {
        let mut config = (*self.config).clone();
        let model = snapshot.model()?;
        if model != config.model && !crate::sim::mutated(crate::sim::Mutation::FactsModelUnrestored)
        {
            retarget_model_prompt(&mut config, model);
        }
        if let Some(thinking) = snapshot.thinking() {
            config.thinking = thinking;
        }
        if let Some(service_tier) = snapshot.service_tier() {
            config.service_tier = service_tier;
        }
        if let Some(reasoning_mode) = snapshot.reasoning_mode() {
            config.reasoning_mode = reasoning_mode;
        }
        if let Some(settings) = opened.settings {
            config.thinking = settings.thinking;
            config.service_tier = settings.service_tier;
            config.reasoning_mode = settings.reasoning_mode;
        }
        if config.prompt_cache_retention.is_none() {
            config.prompt_cache_retention = opened.prompt_cache_retention;
        }
        if config.prompt_cache_ttl.is_none() {
            config.prompt_cache_ttl = opened.prompt_cache_ttl;
        }
        validate_model_thinking(config.model, config.thinking)?;
        validate_model_reasoning_mode(config.model, config.reasoning_mode)?;
        self.config = Arc::new(config);
        self.restored_snapshot = Some(snapshot.clone());
        let resume = snapshot.into_resume()?;
        ensure_workspace(
            &self.context_source,
            &resume.workspace,
            "child workspace no longer resolves to the stored location",
        )?;
        self.lineage_id = Arc::clone(&resume.lineage_id);
        self.prompt_cache_key = Some(Arc::clone(&resume.prompt_cache_key));
        Ok(InitialResume::from_resume(resume).provided_by(Arc::clone(&self.provider_session_id)))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn clean_child(
        &self,
        parent_session_id: &str,
        defaults: TurnDefaults,
        reasoning_mode: ReasoningMode,
        stateless_http: bool,
        host_context: Option<Arc<str>>,
        parent: &execution::Execution,
        child: Option<&str>,
    ) -> Result<(Self, SessionId)> {
        let session_id = match child {
            Some(child) => child.parse::<SessionId>().map_err(|error| {
                NanocodeError::InvalidRequest(format!("child session id {child}: {error}"))
            })?,
            None => SessionId::new(),
        };
        let session_id_text = session_id.to_string();
        let lineage = Lineage::child_of(&self.lineage, parent_session_id, crate::Origin::Subagent);
        let branch_policy = parent.branch_policy(&SessionInfo::new(
            session_id_text.as_str(),
            crate::HarnessFamily::Codex,
            lineage.clone(),
        ))?;
        let mut spawner = self.for_new_thread("spawn", branch_policy)?;
        let mut config = (*self.config).clone();
        retarget_model_prompt(&mut config, defaults.model);
        config.thinking = defaults.thinking;
        config.reasoning_mode = reasoning_mode;
        config.service_tier = defaults.service_tier;
        if stateless_http {
            apply_stateless_http(&mut config);
        }
        spawner.config = Arc::new(config);
        spawner.lineage_id = Arc::from(session_id_text.as_str());
        spawner.prompt_cache_key =
            if crate::sim::mutated(crate::sim::Mutation::ChildInheritsParentSessionCacheKey) {
                self.prompt_cache_key
                    .as_ref()
                    .filter(|key| !crate::prompt_cache::is_prefix_key(key))
                    .cloned()
            } else {
                match self.prompt_cache_key_mode {
                    PromptCacheKeyMode::Explicit => self.prompt_cache_key.clone(),
                    PromptCacheKeyMode::PerSession => Some(Arc::from(session_id_text.as_str())),
                    PromptCacheKeyMode::Prefix => None,
                }
            };
        spawner.context_source = self.codex.context.build();
        spawner.lineage = lineage;
        spawner.codex.host_context = host_context;
        Ok((spawner, session_id))
    }

    pub(super) fn restore_child(
        &self,
        snapshot: ChildState,
        workspace: Option<Arc<str>>,
        parent_session_id: &str,
        host_context: Option<Arc<str>>,
        parent: &execution::Execution,
    ) -> Result<(Agent, AgentEvents)> {
        snapshot.validate()?;
        let session_id = snapshot.session_id.parse::<SessionId>().map_err(|error| {
            NanocodeError::InvalidCheckpoint(format!("invalid child session ID: {error}"))
        })?;
        let origin = match snapshot.lineage.origin {
            crate::Origin::Root => crate::Origin::Subagent,
            origin => origin,
        };
        let lineage = Lineage::child_of(&self.lineage, parent_session_id, origin);
        let branch_policy = parent.branch_policy(&SessionInfo::new(
            snapshot.session_id.as_str(),
            crate::HarnessFamily::Codex,
            lineage.clone(),
        ))?;
        let mut spawner = self.for_new_thread("restore", branch_policy)?;
        spawner.restored_snapshot = snapshot.conversation.clone();
        spawner.lineage = lineage;
        spawner.context_source = spawner.codex.context.build();
        spawner.codex.host_context = host_context;
        spawner.lineage_id = Arc::clone(&snapshot.conversation_id);
        let mut config = (*spawner.config).clone();
        config.retarget(snapshot.model);
        config.thinking = snapshot.thinking;
        config.reasoning_mode = snapshot.reasoning_mode;
        config.service_tier = snapshot.service_tier;
        if snapshot.stateless_http {
            apply_stateless_http(&mut config);
        }
        validate_model_thinking(config.model, config.thinking)?;
        validate_model_reasoning_mode(config.model, config.reasoning_mode)?;
        if let Some(maximum) = config.model.context_window_limit() {
            config.context_window_tokens = config.context_window_tokens.min(maximum);
        }
        spawner.config = Arc::new(config);
        let workspace = snapshot
            .conversation
            .as_ref()
            .map(|conversation| Arc::<str>::from(conversation.workspace()))
            .or(workspace);
        if let Some(workspace) = &workspace {
            ensure_workspace(
                &spawner.context_source,
                workspace,
                "child workspace no longer resolves to the stored location",
            )?;
        }
        let initial = snapshot
            .conversation
            .map(|conversation| -> Result<InitialResume> {
                let resume = conversation.into_resume()?;
                spawner.lineage_id = Arc::clone(&resume.lineage_id);
                spawner.prompt_cache_key = Some(Arc::clone(&resume.prompt_cache_key));
                Ok(InitialResume::from_resume(resume))
            })
            .transpose()?;
        spawner.launch(
            session_id,
            workspace,
            initial,
            crate::session::SessionStart::Restore,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_clean_many(
        &self,
        workspace: Option<Arc<str>>,
        parent_session_id: &str,
        defaults: TurnDefaults,
        count: usize,
        observer: Option<&SpawnObserver>,
        host_context: Option<Arc<str>>,
        parent: &execution::Execution,
    ) -> Result<Vec<(Agent, AgentEvents)>> {
        let host_context = host_context.or_else(|| self.codex.host_context.clone());
        let mut children = Vec::with_capacity(count);
        for _ in 0..count {
            children.push(self.spawn_clean(
                workspace.clone(),
                parent_session_id,
                defaults,
                ReasoningMode::Standard,
                false,
                host_context.clone(),
                parent,
                None,
            )?);
        }
        if let Some(observer) = observer {
            for (child, _) in &children {
                observer(child.session_id());
            }
        }
        Ok(children)
    }
}
