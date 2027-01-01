use nanocode_agent_core::SpawnOptions;

pub struct SpawnRoute {
    pub options: SpawnOptions,
    pub reference: String,
}

impl SpawnRoute {
    pub(crate) fn validate(&self, requested: SpawnOptions) -> std::io::Result<()> {
        let model = self
            .options
            .selected_harness_model()
            .ok_or_else(|| std::io::Error::other("subagent route must select a model"))?;
        let thinking = self
            .options
            .selected_thinking()
            .ok_or_else(|| std::io::Error::other("subagent route must select thinking"))?;
        self.options
            .validate_harness()
            .map_err(std::io::Error::other)?;
        let conflict = if requested
            .selected_harness()
            .is_some_and(|family| family != model.family())
        {
            Some("subagent route conflicts with explicit harness")
        } else if let (Some(req), Some(sel)) = (
            requested.selected_reasoning_mode(),
            self.options.selected_reasoning_mode(),
        ) && req != sel
        {
            Some("subagent route conflicts with explicit reasoning mode")
        } else if requested
            .selected_harness_model()
            .is_some_and(|value| value != model)
            || requested
                .selected_thinking()
                .is_some_and(|value| value != thinking)
        {
            Some("subagent route conflicts with explicit override")
        } else if !model.supports_thinking(thinking) {
            Some("subagent route selected unsupported thinking")
        } else if self.reference.trim().is_empty() {
            Some("empty subagent route reference")
        } else {
            None
        };
        conflict.map_or(Ok(()), |msg| Err(std::io::Error::other(msg)))
    }
}

pub enum SpawnDecision {
    Routed(SpawnRoute),
    Native { reference: String },
}

impl SpawnDecision {
    pub(crate) fn validate(&self, requested: SpawnOptions) -> std::io::Result<()> {
        match self {
            Self::Routed(route) => route.validate(requested),
            Self::Native { reference } if reference.trim().is_empty() => {
                Err(std::io::Error::other("invalid native subagent choice"))
            }
            Self::Native { .. } => Ok(()),
        }
    }

    pub(crate) fn options(&self, requested: SpawnOptions) -> SpawnOptions {
        match self {
            Self::Routed(route) => {
                let mut options = route.options.clone();
                if options.selected_reasoning_mode().is_none() {
                    options.reasoning_mode = requested.selected_reasoning_mode();
                }
                options
            }
            Self::Native { .. } => requested,
        }
    }

    pub(crate) fn reference(&self) -> &str {
        match self {
            Self::Routed(route) => &route.reference,
            Self::Native { reference } => reference,
        }
    }
}

type RouteFuture<'a, T> = crate::runtime::RegistryFuture<'a, T>;

pub trait SpawnRouter: Send + Sync {
    fn resolve<'life0, 'life1, 'life2, 'life3, 'life4, 'async_trait>(
        &'life0 self,
        parent_session_id: &'life1 str,
        role: &'life2 str,
        task: &'life3 str,
        options: SpawnOptions,
        host_context: Option<&'life4 str>,
    ) -> RouteFuture<'async_trait, std::io::Result<SpawnRoute>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        'life4: 'async_trait,
        Self: 'async_trait;

    fn resolve_spawn<'life0, 'life1, 'life2, 'life3, 'life4, 'async_trait>(
        &'life0 self,
        parent_session_id: &'life1 str,
        role: &'life2 str,
        task: &'life3 str,
        options: SpawnOptions,
        host_context: Option<&'life4 str>,
    ) -> RouteFuture<'async_trait, std::io::Result<SpawnDecision>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        'life4: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.resolve(parent_session_id, role, task, options, host_context)
                .await
                .map(SpawnDecision::Routed)
        })
    }

    fn bind(
        &self,
        parent_session_id: &str,
        child_session_id: &str,
        reference: &str,
        host_context: Option<&str>,
    ) -> std::io::Result<()>;
}
