use crate::driver::{Config, Driver, Inner};
use crate::fold::PinnedTemplate;
use crate::nanotools::NanoTools;
use crate::profile::{Ids, Prefix, Profile};
use crate::sim::{Mutation, mutated};
use nanocode_agent_config::{
    HarnessRequest,
    configuration::{
        AgentResult, AgentTools, BuiltinFormats, DelegationAuthority, DelegationTools,
        HostServices, RuntimeBackend, RuntimeRequest, Settings,
    },
};
use nanocode_agent_core::{
    Agent, AgentEvents, AgentHandle, BackendId, ForkPoint, ForkRequest, HarnessFamily, Lineage,
    ModelSelection, ModelTransport, NanocodeError, Origin, Result, ServiceTier, SessionCheckpoint,
    SpawnOptions, Thinking,
    backend::{AgentFactory, BackendFuture, BackendRuntime, ChildJournal},
};
use nanocode_backend_antigravity_client::{Client, Endpoint, GoogleConfig, RetryPolicy, Sender};
use nanocode_durability::{
    CheckpointFormat, DurableOwner, DurableSession, FactLog, InitialSettings, MemoryStore,
    SessionRecord, SharedStore, agent_error,
};
use nanocode_process_contracts::ShellExecutor;
use nanocode_sync::{Atom, OnceCell};
use nanocode_tool_contracts::ToolCollection as _;
use nanocode_tool_host::{ToolExposure, runtime::ToolRuntime};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

pub const FAMILY: &str = "antigravity";
pub const DEFAULT_MODEL: &str = "gemini-4-neon";
const MAINTENANCE_KINDS: &[&str] = &["compact"];

type Direct = Arc<dyn Fn(&HarnessRequest) -> bool + Send + Sync>;
type ResolveGoogle = Arc<dyn Fn() -> BackendFuture<Result<GoogleConfig>> + Send + Sync>;
type CompactionHook<T> = Arc<dyn Fn(String) -> BackendFuture<T> + Send + Sync>;

#[derive(Clone, Default)]
pub(crate) struct CompactionHooks {
    pub(crate) before: Option<CompactionHook<()>>,
    pub(crate) after: Option<CompactionHook<Option<String>>>,
}

#[derive(Clone)]
enum Google {
    Fixed(GoogleConfig),
    Deferred(ResolveGoogle),
}

impl Default for Google {
    fn default() -> Self {
        Self::Fixed(GoogleConfig::default())
    }
}

#[derive(Clone, Default)]
pub struct AntigravityHarness {
    endpoint: Option<Endpoint>,
    google: Google,
    retry: Option<RetryPolicy>,
    model: Option<String>,
    workspace: Option<Arc<Path>>,
    app_data: Option<PathBuf>,
    nanocode_home: Option<PathBuf>,
    sender: Option<Arc<dyn Sender>>,
    direct_tools_for: Option<Direct>,
    direct_subagents: bool,
    host_reinvokes_root: bool,
    steer_preempts_model: bool,
    tool_result_clearing: Option<(u32, u64)>,
    connection: Arc<ConnectionCell>,
    compaction_hooks: CompactionHooks,
}

struct ConnectionCell(Atom<Arc<OnceCell<Connection>>>);

impl Default for ConnectionCell {
    fn default() -> Self {
        Self(Atom::new(Arc::new(OnceCell::new())))
    }
}

#[derive(Clone)]
struct Connection {
    sender: Arc<dyn Sender>,
    endpoint: Endpoint,
}

impl From<GoogleConfig> for AntigravityHarness {
    fn from(google: GoogleConfig) -> Self {
        Self::new().google(google)
    }
}

impl AntigravityHarness {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn endpoint(mut self, endpoint: Endpoint) -> Self {
        self.endpoint = Some(endpoint);
        self
    }

    #[must_use]
    pub fn google(mut self, google: GoogleConfig) -> Self {
        self.google = Google::Fixed(google);
        self
    }

    #[must_use]
    pub fn resolve_google(
        mut self,
        resolve: impl Fn() -> BackendFuture<Result<GoogleConfig>> + Send + Sync + 'static,
    ) -> Self {
        self.google = Google::Deferred(Arc::new(resolve));
        self
    }

    #[must_use]
    pub const fn retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = Some(retry);
        self
    }

    #[must_use]
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    #[must_use]
    pub fn workspace(mut self, workspace: impl Into<PathBuf>) -> Self {
        self.workspace = Some(workspace.into().into());
        self
    }

    #[must_use]
    pub fn app_data(mut self, path: impl Into<PathBuf>) -> Self {
        self.app_data = Some(path.into());
        self
    }

    #[must_use]
    pub fn nanocode_home(mut self, path: impl Into<PathBuf>) -> Self {
        self.nanocode_home = Some(path.into());
        self
    }

    #[must_use]
    pub fn sender(mut self, sender: Arc<dyn Sender>) -> Self {
        self.sender = Some(sender);
        self
    }

    #[must_use]
    pub fn direct_tools_for<F>(mut self, direct_tools_for: F) -> Self
    where
        F: Fn(&HarnessRequest) -> bool + Send + Sync + 'static,
    {
        self.direct_tools_for = Some(Arc::new(direct_tools_for));
        self
    }

    #[must_use]
    pub const fn direct_subagents(mut self, enabled: bool) -> Self {
        self.direct_subagents = enabled;
        self
    }

    #[must_use]
    pub const fn host_reinvokes_root(mut self, reinvokes: bool) -> Self {
        self.host_reinvokes_root = reinvokes;
        self
    }

    #[must_use]
    pub const fn steer_preempts_model(mut self, preempts: bool) -> Self {
        self.steer_preempts_model = preempts;
        self
    }

    #[must_use]
    pub const fn tool_result_clearing(mut self, keep: u32, at_least_tokens: u64) -> Self {
        self.tool_result_clearing = Some((keep, at_least_tokens));
        self
    }

    #[must_use]
    pub fn before_compaction(
        mut self,
        hook: impl Fn(String) -> BackendFuture<()> + Send + Sync + 'static,
    ) -> Self {
        self.compaction_hooks.before = Some(Arc::new(hook));
        self
    }

    #[must_use]
    pub fn after_compaction(
        mut self,
        hook: impl Fn(String) -> BackendFuture<Option<String>> + Send + Sync + 'static,
    ) -> Self {
        self.compaction_hooks.after = Some(Arc::new(hook));
        self
    }

    pub fn reset_connection(&self) {
        if !mutated(Mutation::SubscriptionHarnessResetSkipped) {
            self.connection.0.set(Arc::new(OnceCell::new()));
        }
    }

    pub fn selection(model: impl Into<String>) -> ModelSelection {
        ModelSelection::new(HarnessFamily::new(FAMILY), model)
    }
}

pub fn level(model: &ModelSelection, thinking: Thinking) -> Option<&'static str> {
    match thinking {
        Thinking::None => Some("MINIMAL"),
        Thinking::Low => Some("LOW"),
        Thinking::Medium => Some("MEDIUM"),
        Thinking::Xhigh
            if model.supports_thinking(Thinking::Xhigh) && !mutated(Mutation::XhighAsHigh) =>
        {
            Some("XHIGH")
        }
        _ => Some("HIGH"),
    }
}

impl BuiltinFormats for AntigravityHarness {
    fn builtin_formats() -> Vec<Arc<dyn CheckpointFormat>> {
        vec![Arc::new(crate::durability::AntigravityCheckpointFormat)]
    }

    fn gate_extracts() -> Vec<(BackendId, Arc<dyn nanocode_gates::Extract>)> {
        vec![(
            BackendId::new(FAMILY),
            Arc::new(crate::AntigravityExtract::new(Vec::new())),
        )]
    }
}

impl RuntimeBackend for AntigravityHarness {
    fn id(&self) -> BackendId {
        BackendId::new(FAMILY)
    }

    fn is_harness(&self) -> bool {
        true
    }

    fn default_model(&self) -> ModelSelection {
        Self::selection(
            self.model
                .clone()
                .unwrap_or_else(|| DEFAULT_MODEL.to_owned()),
        )
    }

    fn default_thinking(&self) -> Option<Thinking> {
        mutated(Mutation::HarnessDefaultsHigh).then_some(Thinking::High)
    }

    fn validate_model(&self, model: &str) -> Result<()> {
        let lower = model.to_ascii_lowercase();
        if lower.starts_with("gemini") || lower.starts_with("claude") {
            Ok(())
        } else {
            Err(NanocodeError::InvalidRequest(format!(
                "the antigravity harness runs gemini-* models (or claude-* through an Antigravity gateway), not {model:?}"
            )))
        }
    }

    fn checkpoint_format(&self) -> Option<Arc<dyn CheckpointFormat>> {
        Some(Arc::new(crate::durability::AntigravityCheckpointFormat))
    }

    fn gate_extract(&self, tools: Vec<String>) -> Option<Arc<dyn nanocode_gates::Extract>> {
        Some(Arc::new(crate::AntigravityExtract::new(tools)))
    }

    fn build(&self, request: RuntimeRequest) -> BackendFuture<AgentResult> {
        let harness = self.clone();
        Box::pin(async move { harness.assemble_child(request, None, None, false).await })
    }
}

impl AntigravityHarness {
    async fn assemble_child(
        &self,
        request: RuntimeRequest,
        explicit: Option<Lineage>,
        parent_template: Option<PinnedTemplate>,
        inherited_fast: bool,
    ) -> AgentResult {
        let invalid = |error: String| NanocodeError::InvalidRequest(error);
        let RuntimeRequest {
            request: mut spec,
            settings: recipe_settings,
            defaults: recipe_defaults,
            workspace,
            subagents: recipe_subagents,
            services,
        } = request;
        let workspace = match &self.workspace {
            Some(path) if !mutated(Mutation::IgnoreWorkspaceOverride) => Arc::clone(path),
            _ => workspace,
        };
        let settings = recipe_settings.clone().or(&recipe_defaults);
        let direct = !mutated(Mutation::DirectToolsIgnored)
            && self.direct_tools_for.as_ref().is_some_and(|f| f(&spec));
        let remote = settings
            .tools
            .as_ref()
            .is_some_and(AgentTools::has_code_mode_host);
        let subagents = recipe_subagents
            .clone()
            .filter(|_| !direct || remote || self.direct_subagents || spec.parent.is_some());
        let model = spec.model.clone();
        let session = spec
            .durable_state
            .as_ref()
            .map(|state| state.state_id().to_owned())
            .or_else(|| spec.options.session_id.clone())
            .or_else(|| spec.checkpoint.as_ref().map(|c| c.session_id().to_owned()))
            .unwrap_or_else(|| {
                new_id(&format!(
                    "{}{:?}",
                    model.as_str(),
                    nanocode_platform::system_time()
                ))
            });
        let recipe_workspace = Arc::clone(&workspace);
        let workspace = spec
            .spawn_factory
            .working_directory(&session)?
            .map_or(workspace, Arc::from);
        let mut fresh = false;
        let cell = self.connection.0.read(Arc::clone);
        let Connection { sender, endpoint } = cell
            .get_or_try_init(|| async {
                fresh = true;
                let sender = match self.sender.clone() {
                    Some(sender) => sender,
                    None => native_sender()?,
                };
                let endpoint = match self.endpoint.clone() {
                    Some(endpoint) => endpoint,
                    None => {
                        let google = match &self.google {
                            Google::Fixed(config) => config.clone(),
                            Google::Deferred(resolve) => resolve().await?,
                        };
                        Endpoint::discover(
                            &google,
                            &|name: &str| std::env::var(name).ok(),
                            Arc::clone(&sender),
                            model.as_str(),
                        )
                        .await
                        .map_err(invalid)?
                    }
                };
                Ok::<_, NanocodeError>(Connection { sender, endpoint })
            })
            .await?
            .clone();
        let notice = endpoint.notice.clone().filter(|_| fresh);
        if endpoint.route.is_vertex() && model.as_str().to_ascii_lowercase().starts_with("claude") {
            return Err(invalid(format!(
                "{} on Vertex AI is served by Anthropic's Model Garden publisher (streamRawPredict with the Messages API), not the Gemini generateContent API the antigravity harness speaks; run it with --harness claude and CLAUDE_CODE_USE_VERTEX=1 (ANTHROPIC_VERTEX_PROJECT_ID, CLOUD_ML_REGION), which uses the same Application Default Credentials",
                model.as_str()
            )));
        }
        let mut client = Client::new(endpoint, sender);
        if let Some(retry) = self.retry {
            client = client.with_retry(retry);
        }
        let initial_notice = (!remote
            && spec.checkpoint.is_none()
            && !matches!(settings.tools, Some(AgentTools::PerAgent(_))))
        .then(|| spec.durable_state.as_ref())
        .flatten()
        .filter(|state| {
            state
                .described_record()
                .is_some_and(|r| r.initial.is_none())
        })
        .and_then(|state| {
            services.initial_notice(
                state.state_id(),
                spec.parent.as_ref().map(AgentHandle::session_id),
            )
        });
        let mut durable = match spec.durable_state.take() {
            Some(state) if state.facts_only() && state.facts().is_some() => {
                Some(acquire_facts(state).await?)
            }
            Some(state) => Some(acquire(state, spec.thinking, inherited_fast).await?),
            None => None,
        };
        let stored = durable.as_ref().and_then(|d| d.stored.clone());
        let pages = durable.as_mut().and_then(|d| d.pages.take());
        let imported = match (&stored, &spec.checkpoint) {
            (None, Some(checkpoint)) => Some(
                checkpoint
                    .payload()
                    .decode::<Value>()
                    .map_err(|error| NanocodeError::InvalidCheckpoint(error.to_string()))?,
            ),
            _ => None,
        };
        let only = durable.as_ref().is_some_and(|d| d.only);
        let forked =
            only && explicit.is_some() && stored.is_none() && !mutated(Mutation::FactsForkBased);
        let facts = match durable.as_ref().and_then(|d| d.log.clone()) {
            Some(log) => {
                let facts = crate::facts::AntigravityFacts::open(log, only).await?;
                if let Some(payload) = stored.as_ref().or(imported.as_ref()).filter(|_| !forked) {
                    crate::record::import_base(&facts, &session, payload).await?;
                }
                Some(facts)
            }
            None => None,
        };
        let folded = match facts.as_ref().filter(|_| only) {
            Some(facts) => Some(facts.read(Folded::of).await?),
            None => None,
        };
        let folded_template = match (&folded, &facts) {
            (Some(folded), _) => folded.template.clone(),
            (None, Some(facts)) => facts.read(|fold| fold.template().cloned()).await?,
            (None, None) => None,
        };
        let child = explicit.is_some() && !mutated(Mutation::FactsChildModelUnrestored);
        let folded_settings = folded.as_ref().filter(|_| explicit.is_none() || child);
        let model = stored
            .as_ref()
            .or(imported.as_ref())
            .and_then(crate::driver::payload_model)
            .or_else(|| folded_settings.and_then(|f| f.model.clone()))
            .filter(|stored| stored.family() == model.family())
            .unwrap_or(model);
        let thinking = durable
            .as_ref()
            .and_then(|d| d.initial.map(|i| i.thinking))
            .or_else(|| {
                let thinking = folded_settings?.thinking?;
                let explicit_set = !child
                    && spec.thinking != model.default_thinking()
                    && !mutated(Mutation::FoldedSettingsOverride);
                (!explicit_set).then_some(thinking)
            })
            .unwrap_or(spec.thinking);
        let fast_mode = if let Some(payload) = stored.as_ref().or(imported.as_ref()) {
            crate::durability::checkpoint_fast_mode(payload).map_err(agent_error)?
        } else if let Some(initial) = durable.as_ref().and_then(|d| d.initial) {
            model
                .capabilities(ModelTransport::Native)
                .check_service_tier(initial.service_tier)?;
            initial.service_tier != ServiceTier::Standard
        } else {
            folded_settings
                .and_then(|f| f.fast_mode)
                .unwrap_or(inherited_fast)
        };
        let fresh = folded
            .as_ref()
            .is_none_or(|f| f.resumed.contents.is_empty());
        if explicit
            .as_ref()
            .is_some_and(|l| matches!(l.origin, Origin::Fork | Origin::SideConversation))
            && forked
            && imported.is_some()
            && !fresh
            && !mutated(Mutation::FactsForkOverHistory)
        {
            return Err(NanocodeError::InvalidCheckpoint(
                "a fork opened on a session that already holds history".into(),
            ));
        }
        let initial_notice =
            initial_notice.filter(|_| stored.is_none() && imported.is_none() && fresh);
        let committed = stored.is_some() || imported.is_some() || !fresh;
        let lineage = explicit
            .or_else(|| {
                durable
                    .as_ref()
                    .and_then(|d| d.record.as_ref())
                    .map(|r| r.lineage.clone())
            })
            .or_else(|| spec.checkpoint.as_ref().map(|c| c.lineage().clone()))
            .or_else(|| {
                spec.parent.as_ref().map(|parent| {
                    Lineage::new(
                        parent.root_session_id(),
                        Some(parent.session_id().to_owned()),
                        Origin::Subagent,
                        1,
                    )
                })
            })
            .unwrap_or_else(|| Lineage::root(session.clone()));
        let profile = Profile::for_model(model.as_str()).with_level(level(&model, thinking));
        let root = spec
            .parent
            .as_ref()
            .map_or_else(|| session.clone(), |p| p.root_session_id().to_owned());
        let factory = Arc::new(AntigravityFactory {
            recipe: Arc::new(Recipe {
                harness: self.clone(),
                settings: recipe_settings,
                defaults: recipe_defaults,
                workspace: recipe_workspace,
                subagents: recipe_subagents,
                services: Arc::clone(&services),
                routed: spec.spawn_factory.clone(),
                branches: durable
                    .as_ref()
                    .and_then(|d| d.record.clone().map(|r| (d.store.clone(), r))),
                facts: durable
                    .as_ref()
                    .filter(|d| d.only)
                    .map(|d| d.store.clone())
                    .filter(|_| {
                        initial_notice.is_none() || !mutated(Mutation::FactsDeferredChildInMemory)
                    }),
            }),
            parent: Atom::new(None),
        });
        let handle = AgentHandle::new(
            session.clone(),
            model.clone(),
            Arc::clone(&factory) as Arc<dyn AgentFactory>,
        )
        .with_root_session_id(root)
        .with_origin(lineage.origin)
        .with_spawn_factory(spec.spawn_factory.clone())
        .with_child_journal(durable.as_ref().map(|d| d.journal.clone()));
        let app_data = self
            .app_data
            .clone()
            .unwrap_or_else(|| home(&workspace).join(".nanocode").join("antigravity"));
        let brain = app_data.join("brain").join(&session);
        let selected = match &settings.tools {
            Some(tools) => tools.materialize(handle.clone()),
            None if mutated(Mutation::DefaultToolsMissing) => nanocode_tool_host::Tools::builder()
                .without_defaults()
                .build(),
            None => crate::tools::default_tools(
                workspace.to_path_buf(),
                app_data.clone(),
                default_shell(services.as_ref())?,
                Arc::new(crate::tools::GoogleSearch {
                    client: client.clone(),
                    model: profile.model.clone(),
                }),
            ),
        }
        .map_err(|e| invalid(e.to_string()))?;
        let selected = services
            .prepare_tools(&handle, selected, durable.as_ref().map(|d| d.store.clone()))
            .map_err(|e| invalid(e.to_string()))?;
        let mut additive = services.shared_tools(remote).await?;
        if let Some(subagents) = &subagents {
            additive.extend(if direct {
                subagents.direct_tools(handle.clone(), DelegationAuthority::Turn)
            } else {
                subagents.tools(handle.clone(), DelegationAuthority::Turn)
            });
        }
        let selected = if direct {
            selected
                .into_builder()
                .exposure(ToolExposure::DirectOnly)
                .build()
                .map_err(|e| invalid(e.to_string()))?
        } else {
            selected
        };
        #[cfg(not(target_family = "wasm"))]
        let selected =
            if settings.providers.is_empty() || mutated(Mutation::ConfiguredProvidersMissing) {
                selected
            } else {
                settings
                    .providers
                    .iter()
                    .fold(selected.into_builder(), |builder, provider| {
                        builder.shared_provider(Arc::clone(provider))
                    })
                    .build()
                    .map_err(|e| invalid(e.to_string()))?
            };
        let selected = selected
            .add_shared_tools(additive)?
            .for_session(&handle.session_environment())
            .for_backend(handle.session_id(), FAMILY);
        let runtime = ToolRuntime::new_with_tools(workspace.to_path_buf(), Vec::new(), &selected);
        let nano = NanoTools::new(runtime, &selected, &session, profile.claude_read_file);
        let skills = skills(&workspace);
        let mut system = crate::prompts::system(&crate::prompts::Environment {
            os: OS,
            workspace: &workspace,
            skills: &skills,
        });
        let local_paths = durable.is_none() || settings.tools.is_none();
        let extra = settings
            .instructions
            .as_deref()
            .filter(|extra| !extra.trim().is_empty());
        let before_instructions = mutated(Mutation::SessionPrefixUnique)
            || (local_paths && mutated(Mutation::SessionPathsBeforeInstructions));
        let push_section = |out: &mut String, part: &str| {
            out.push('\n');
            out.push_str(part);
        };
        if before_instructions {
            push_section(
                &mut system,
                &crate::prompts::session_information(&app_data, &session),
            );
        }
        let rules = (!mutated(Mutation::UserRulesDropped))
            .then(|| user_rules(self.nanocode_home.as_deref(), &workspace))
            .flatten();
        if let Some(rules) = &rules {
            push_section(&mut system, rules);
        }
        if let Some(extra) = extra {
            push_section(&mut system, extra);
        }
        if local_paths && !before_instructions {
            push_section(
                &mut system,
                &crate::prompts::session_information(&app_data, &session),
            );
        }
        let is_fork = matches!(lineage.origin, Origin::Fork | Origin::SideConversation);
        let pinned_source = folded_template
            .filter(|_| !mutated(Mutation::ResumeRebuildsPrefix))
            .or_else(|| {
                parent_template.filter(|_| is_fork && !mutated(Mutation::ForkPrefixDiverges))
            });
        let (pinned_template, tool_result_clearing, pending_system_notice) =
            if let Some(pinned) = pinned_source {
                let notice = if system != pinned.system {
                    Some(crate::prompts::template_drift_notice(
                        &pinned.system,
                        &system,
                    ))
                } else if mutated(Mutation::ReopenDropsRestoredContext) {
                    None
                } else {
                    Some(crate::prompts::template_restore_notice(
                        rules.as_deref(),
                        extra,
                    ))
                };
                let clearing = pinned.clearing;
                (pinned, clearing, notice)
            } else {
                (
                    PinnedTemplate {
                        system,
                        declarations: nano.declarations.clone(),
                        clearing: self.tool_result_clearing,
                    },
                    self.tool_result_clearing,
                    None,
                )
            };
        let prefix = Prefix::new(&pinned_template.system, &pinned_template.declarations);
        let ids = Ids {
            cascade: session.clone(),
            trajectory: new_id(&format!("trajectory{session}")),
        };
        let (runtime, events) = BackendRuntime::new(session.clone());
        let runtime = runtime.with_lineage(lineage.clone());
        let logs = durable
            .is_none()
            .then(|| brain.join(".system_generated").join("logs"));
        let (owner, keep) = match durable {
            Some(d) => (Some(d.owner), Some(d.session)),
            None => (None, None),
        };
        let mut images = settings.images.unwrap_or_default();
        if facts
            .as_ref()
            .is_some_and(crate::facts::AntigravityFacts::keeps_only_facts)
        {
            images = images.inlined();
        }
        let driver = Driver::new(Config {
            client,
            profile,
            prefix,
            ids,
            nano,
            model,
            thinking,
            session,
            host_context: spec.host_context,
            logs,
            notice,
            durable: owner,
            lineage,
            workspace: workspace.to_string_lossy().into_owned(),
            events: runtime.events(),
            keep,
            handle,
            committed,
            facts,
            host_reinvokes_root: self.host_reinvokes_root,
            steer_preempts_model: self.steer_preempts_model,
            tool_result_clearing,
            images,
            pinned_template,
            pending_system_notice,
            compaction_hooks: self.compaction_hooks.clone(),
        });
        driver.inner.set_fast_mode(fast_mode)?;
        factory.parent.set(Some(Arc::downgrade(&driver.inner)));
        let driver = match folded {
            Some(folded) => driver.restore_facts(folded.resumed),
            None => driver,
        };
        let driver = match (stored, imported) {
            (Some(stored), _) => {
                let driver = driver.restore_payload(&stored)?;
                if let Some(pages) = pages {
                    drop(driver.inner.pages.put(pages));
                }
                driver
            }
            (None, Some(imported)) => {
                let driver = driver.restore_payload(&imported)?;
                driver.import().await?;
                if forked && is_fork {
                    driver.inner.seed_fork().await?;
                }
                driver
            }
            (None, None) => driver,
        };
        let Some(text) = initial_notice else {
            return Ok((runtime.bind(driver), events));
        };
        driver.seed_notice(&text);
        let built = Agent::persist_created(Ok((runtime.bind(driver), events))).await?;
        services.initial_notice_committed(&built.0, text);
        Ok(built)
    }
}

struct Recipe {
    harness: AntigravityHarness,
    settings: Settings,
    defaults: Settings,
    workspace: Arc<Path>,
    subagents: Option<Arc<dyn DelegationTools>>,
    services: Arc<dyn HostServices>,
    routed: Arc<dyn AgentFactory>,
    branches: Option<(SharedStore, SessionRecord)>,
    facts: Option<SharedStore>,
}

struct AntigravityFactory {
    recipe: Arc<Recipe>,
    parent: Atom<Option<Weak<Inner>>>,
}

impl Clone for AntigravityFactory {
    fn clone(&self) -> Self {
        Self {
            recipe: Arc::clone(&self.recipe),
            parent: Atom::new(self.parent.get().as_ref().clone()),
        }
    }
}

struct Child {
    model: ModelSelection,
    thinking: Thinking,
    session: String,
    lineage: Lineage,
    checkpoint: Option<SessionCheckpoint>,
    host_context: Option<Arc<str>>,
    minted: bool,
    parent_template: Option<PinnedTemplate>,
}

impl AntigravityFactory {
    fn owner(&self) -> Result<Arc<Inner>> {
        self.parent
            .get()
            .as_ref()
            .as_ref()
            .and_then(Weak::upgrade)
            .filter(|inner| inner.life() == crate::driver::OPEN)
            .ok_or(NanocodeError::AgentStopped)
    }

    async fn durable(&self, child: &Child) -> Result<Option<DurableSession>> {
        use crate::sim::{Mutation, mutated};
        if let Some(store) = &self.recipe.facts {
            let fork = matches!(
                child.lineage.origin,
                Origin::Fork | Origin::SideConversation
            );
            let in_memory = match (fork, child.minted) {
                (true, _) => mutated(Mutation::FactsForkInMemory),
                (false, true) => mutated(Mutation::FactsBatchInMemory),
                (false, false) => mutated(Mutation::FactsChildInMemory),
            };
            if in_memory {
                return Ok(None);
            }
            let record = (!mutated(Mutation::FactsChildUnrecorded)).then(|| {
                SessionRecord::root(
                    child.session.clone(),
                    child.model.clone(),
                    Some(self.recipe.workspace.to_path_buf()),
                )
                .with_lineage(child.lineage.clone())
            });
            return DurableSession::open_shared_described(
                store.clone(),
                child.session.clone(),
                None,
                record,
            )
            .await
            .map(Some)
            .map_err(agent_error);
        }
        let Some((store, record)) = &self.recipe.branches else {
            return Ok(None);
        };
        let record = record
            .derive(child.session.clone(), child.lineage.origin)
            .with_lineage(child.lineage.clone());
        DurableSession::prepare_shared_described(
            store.clone(),
            child.session.clone(),
            None,
            Some(record),
        )
        .await
        .map(Some)
        .map_err(agent_error)
    }

    async fn build(&self, parent: AgentHandle, child: Child) -> Result<(Agent, AgentEvents)> {
        let inherited_fast = child.model.supports_fast_mode() && self.owner()?.fast_mode();
        let durable_state = self.durable(&child).await?;
        let recipe = &self.recipe;
        let request = RuntimeRequest {
            request: HarnessRequest {
                model: child.model,
                thinking: child.thinking,
                options: SpawnOptions::new().session_id(child.session),
                parent: Some(parent),
                host_context: child.host_context,
                checkpoint: child.checkpoint,
                durable_state,
                spawn_factory: Arc::clone(&recipe.routed),
            },
            settings: recipe.settings.clone(),
            defaults: recipe.defaults.clone(),
            workspace: Arc::clone(&recipe.workspace),
            subagents: recipe.subagents.clone(),
            services: Arc::clone(&recipe.services),
        };
        recipe
            .harness
            .assemble_child(
                request,
                Some(child.lineage),
                child.parent_template,
                inherited_fast,
            )
            .await
    }

    fn fork_payload(inner: &Inner, point: ForkPoint) -> Result<Value> {
        let invalid =
            |error: serde_json::Error| NanocodeError::InvalidCheckpoint(error.to_string());
        let payload = match point {
            ForkPoint::Latest => inner.at_latest_boundary(|state| inner.payload(state)),
            ForkPoint::Turn(result) => result
                .checkpoint()
                .ok_or(NanocodeError::ReplayedCheckpointUnavailable)?
                .payload()
                .decode()
                .map_err(invalid)?,
            ForkPoint::Checkpoint(checkpoint) => {
                checkpoint.require_family(HarnessFamily::new(FAMILY))?;
                checkpoint.payload().decode().map_err(invalid)?
            }
            _ => {
                return Err(NanocodeError::UnsupportedCapability {
                    capability: "fork_point",
                });
            }
        };
        if payload
            .get("contents")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
        {
            return Err(NanocodeError::ForkBeforeCompletedTurn);
        }
        Ok(payload)
    }
}

impl AgentFactory for AntigravityFactory {
    fn ensure_available(&self, _parent: AgentHandle) -> BackendFuture<Result<()>> {
        let available = self.owner().map(drop);
        Box::pin(async move { available })
    }

    fn settings(&self, _parent: AgentHandle) -> BackendFuture<Result<(ModelSelection, Thinking)>> {
        let settings = self
            .owner()
            .map(|inner| (inner.config.model.clone(), inner.thinking()));
        Box::pin(async move { settings })
    }

    fn spawn(
        &self,
        parent: AgentHandle,
        options: SpawnOptions,
        host_context: Option<Arc<str>>,
    ) -> BackendFuture<Result<(Agent, AgentEvents)>> {
        let (owner, this) = (self.owner(), self.clone());
        Box::pin(async move {
            let inner = owner?;
            let minted = options.session_id.is_none();
            let session = options
                .session_id
                .clone()
                .unwrap_or_else(|| nanocode_platform::uuid_v7().to_string());
            let options = options.resolve(inner.config.model.clone(), inner.thinking())?;
            let model = options
                .selected_harness_model()
                .ok_or(NanocodeError::BackendContract {
                    detail: "resolved spawn options carry a model",
                })?;
            if model.family() != HarnessFamily::new(FAMILY) {
                return Err(NanocodeError::UnsupportedCapability {
                    capability: "cross_family_spawn",
                });
            }
            let child = Child {
                thinking: options.thinking.unwrap_or_else(|| inner.thinking()),
                model,
                lineage: Lineage::child_of(
                    &inner.config.lineage,
                    inner.config.session.clone(),
                    Origin::Subagent,
                ),
                session,
                checkpoint: None,
                host_context,
                minted,
                parent_template: None,
            };
            this.build(parent, child).await
        })
    }

    fn fork(
        &self,
        parent: AgentHandle,
        request: ForkRequest,
    ) -> BackendFuture<Result<(Agent, AgentEvents)>> {
        let (owner, this) = (self.owner(), self.clone());
        Box::pin(async move {
            let inner = owner?;
            let requested = request.requested_session_id().map(str::to_owned);
            let (point, origin) = request.into_parts();
            if !matches!(origin, Origin::Fork | Origin::SideConversation) {
                return Err(NanocodeError::InvalidRequest(
                    "a fork must be a fork or a side conversation".into(),
                ));
            }
            let mut payload = Self::fork_payload(&inner, point)?;
            if let Some(map) = payload.as_object_mut() {
                map.insert("operation".to_owned(), Value::Null);
                map.insert("progress".to_owned(), Value::Null);
            }
            let session = requested
                .filter(|_| !mutated(Mutation::ForkIdMinted))
                .unwrap_or_else(|| nanocode_platform::uuid_v7().to_string());
            let lineage =
                Lineage::child_of(&inner.config.lineage, inner.config.session.clone(), origin);
            let thinking = inner.thinking();
            let checkpoint = SessionCheckpoint::native(
                session.clone(),
                inner.config.model.clone(),
                thinking,
                lineage.clone(),
                session.clone(),
                None,
                true,
                payload,
            );
            let parent_template = (!mutated(Mutation::ForkPrefixDiverges))
                .then(|| inner.config.pinned_template.clone());
            let child = Child {
                model: inner.config.model.clone(),
                thinking,
                session,
                lineage,
                checkpoint: Some(checkpoint),
                host_context: None,
                minted: true,
                parent_template,
            };
            this.build(parent, child).await
        })
    }

    fn restore(
        &self,
        parent: AgentHandle,
        checkpoint: SessionCheckpoint,
        host_context: Option<Arc<str>>,
    ) -> BackendFuture<Result<(Agent, AgentEvents)>> {
        let (owner, this) = (self.owner(), self.clone());
        Box::pin(async move {
            owner?;
            checkpoint.validate()?;
            checkpoint.require_family(HarnessFamily::new(FAMILY))?;
            let child = Child {
                model: checkpoint.model(),
                thinking: checkpoint.thinking(),
                session: checkpoint.session_id().to_owned(),
                lineage: checkpoint.lineage().clone(),
                checkpoint: Some(checkpoint),
                host_context,
                minted: false,
                parent_template: None,
            };
            this.build(parent, child).await
        })
    }
}

struct Folded {
    model: Option<ModelSelection>,
    thinking: Option<Thinking>,
    fast_mode: Option<bool>,
    resumed: crate::fold::Resumed,
    template: Option<PinnedTemplate>,
}

impl Folded {
    fn of(fold: &crate::fold::AntigravityFold) -> Self {
        let settings = fold.settings().cloned();
        Self {
            model: settings.as_ref().map(|(model, _)| model.clone()),
            fast_mode: settings.as_ref().map(|_| fold.fast_mode()),
            thinking: settings.map(|(_, thinking)| thinking),
            resumed: fold.resumed(),
            template: fold.template().cloned(),
        }
    }
}

struct Acquired {
    log: Option<Arc<dyn FactLog>>,
    only: bool,
    owner: DurableOwner,
    session: DurableSession,
    journal: ChildJournal,
    store: SharedStore,
    stored: Option<Value>,
    pages: Option<crate::pages::Pages>,
    initial: Option<InitialSettings>,
    record: Option<SessionRecord>,
}

async fn acquire(state: DurableSession, thinking: Thinking, fast_mode: bool) -> Result<Acquired> {
    let (journal, store) = (state.child_journal(), state.shared_store());
    let (owner, stored) = state
        .acquire_agent_with_initial(InitialSettings {
            thinking,
            service_tier: ServiceTier::from_fast_mode(fast_mode),
        })
        .await
        .map_err(agent_error)?;
    owner
        .abandon_stale_kinds(MAINTENANCE_KINDS)
        .await
        .map_err(agent_error)?;
    let record = state.record().await.map_err(agent_error)?;
    let (stored, pages) = match stored {
        Some(payload) => {
            let stored = owner
                .load_payload(payload)
                .await
                .map_err(agent_error)?
                .decode::<Value>()
                .map_err(agent_error)?;
            let (stored, pages) = crate::control::hydrate_payload(&owner, stored)
                .await
                .map_err(agent_error)?;
            (Some(stored), pages)
        }
        None => (None, None),
    };
    let initial = stored
        .is_none()
        .then(|| record.as_ref().and_then(|record| record.initial))
        .flatten();
    Ok(Acquired {
        log: state.facts(),
        only: false,
        owner,
        session: state,
        journal,
        store,
        stored,
        pages,
        initial,
        record,
    })
}

async fn acquire_facts(state: DurableSession) -> Result<Acquired> {
    let scratch = DurableSession::open_scratch(
        MemoryStore::owned().map_err(agent_error)?,
        state.state_id().to_owned(),
        None,
    )
    .await
    .map_err(agent_error)?;
    let journal = if mutated(Mutation::FactsJournalOnStore) {
        &state
    } else {
        &scratch
    };
    let (owner, _) = journal.acquire_agent().await.map_err(agent_error)?;
    Ok(Acquired {
        log: state.facts(),
        only: true,
        owner,
        journal: state.child_journal(),
        store: state.shared_store(),
        session: scratch,
        stored: None,
        pages: None,
        initial: None,
        record: None,
    })
}

#[cfg(not(target_family = "wasm"))]
const OS: &str = std::env::consts::OS;
#[cfg(target_family = "wasm")]
const OS: &str = "linux";

#[cfg(not(target_family = "wasm"))]
fn native_sender() -> Result<Arc<dyn Sender>> {
    Client::native_sender().map_err(|error| NanocodeError::InvalidRequest(error.to_string()))
}

#[cfg(target_family = "wasm")]
fn native_sender() -> Result<Arc<dyn Sender>> {
    Err(NanocodeError::InvalidRequest(
        "the antigravity harness on wasm needs a host sender: AntigravityHarness::sender".into(),
    ))
}

#[cfg(not(target_family = "wasm"))]
fn home(_workspace: &Path) -> PathBuf {
    std::env::var_os("HOME").map_or_else(std::env::temp_dir, PathBuf::from)
}

#[cfg(target_family = "wasm")]
fn home(workspace: &Path) -> PathBuf {
    workspace.to_path_buf()
}

#[cfg(not(target_family = "wasm"))]
fn default_shell(services: &dyn HostServices) -> Result<Arc<dyn ShellExecutor>> {
    Ok(services.process_executors().shell(Vec::new()))
}

#[cfg(target_family = "wasm")]
fn default_shell(_services: &dyn HostServices) -> Result<Arc<dyn ShellExecutor>> {
    Err(NanocodeError::InvalidRequest(
        "the antigravity harness on wasm needs its tools from the host: antigravity::host_tools"
            .into(),
    ))
}

#[cfg(target_family = "wasm")]
const fn user_rules(_nanocode_home: Option<&Path>, _workspace: &Path) -> Option<String> {
    None
}

#[cfg(not(target_family = "wasm"))]
fn user_rules(nanocode_home: Option<&Path>, workspace: &Path) -> Option<String> {
    let global = match nanocode_home {
        Some(path) => Some(nanocode_home::global_instructions_cached(path)),
        None => nanocode_home::AgentHome::from_env()
            .ok()
            .map(|home| home.global_instructions_cached()),
    };
    let project = nanocode_home::project_instructions_cached(workspace);
    for diagnostic in global
        .iter()
        .flat_map(|i| i.diagnostics.iter())
        .chain(project.diagnostics.iter())
    {
        if matches!(diagnostic.level, nanocode_home::Level::Warning) {
            nanocode_trace::warn!(
                path = %diagnostic.path.display(),
                message = %diagnostic.message,
                "instruction file skipped"
            );
        }
    }
    crate::prompts::user_rules(
        global.and_then(|i| i.combined()).as_deref(),
        project.combined().as_deref(),
    )
}

#[cfg(target_family = "wasm")]
const fn skills(_workspace: &Path) -> Vec<(String, String, String)> {
    Vec::new()
}

#[cfg(not(target_family = "wasm"))]
fn skills(workspace: &Path) -> Vec<(String, String, String)> {
    let Ok(home) = nanocode_home::AgentHome::from_env() else {
        return Vec::new();
    };
    let project = nanocode_home::ProjectHome::discover(workspace);
    home.skills_for(&project)
        .skills
        .into_iter()
        .map(|skill| {
            let text = std::fs::read_to_string(&skill.skill_md).unwrap_or_default();
            let description = text
                .strip_prefix("---")
                .and_then(|rest| rest.split_once("\n---"))
                .and_then(|(front, _)| {
                    front
                        .lines()
                        .find_map(|line| line.strip_prefix("description:"))
                        .map(|value| value.trim().trim_matches('"').to_owned())
                })
                .unwrap_or_default();
            (
                skill.name,
                skill.skill_md.display().to_string(),
                description,
            )
        })
        .collect()
}

pub(crate) fn new_id(seed: &str) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut first = DefaultHasher::new();
    (seed, 1_u8).hash(&mut first);
    let mut second = DefaultHasher::new();
    (seed, 2_u8).hash(&mut second);
    let hex = format!("{:016x}{:016x}", first.finish(), second.finish());
    format!(
        "{}-{}-4{}-a{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[13..16],
        &hex[17..20],
        &hex[20..32]
    )
}
