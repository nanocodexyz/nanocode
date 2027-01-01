use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

#[cfg(not(target_family = "wasm"))]
use std::{any::Any, ffi::OsString, path::PathBuf};

#[cfg(not(target_family = "wasm"))]
use nanocode_code_mode::{
    code_mode::{CellGuard, CellJournals},
    remote::{CodeModeExecutors, HandAuthorizer},
};
use nanocode_code_mode::{embedded::host_owned_name, remote::HandEnvironment};
use nanocode_tool_contracts::ToolSettings;
#[cfg(not(target_family = "wasm"))]
pub use nanocode_tool_provider::DynamicToolProvider;
pub use nanocode_tool_provider::ToolExposure;
pub use nanocode_tools::ToolsBuildError;

#[cfg(not(target_family = "wasm"))]
use crate::attachment::{
    AttachmentError, ProcessRouteStore, RemoteMode, RemoteRoute, RemoteRunnerCatalog, RunnerRouting,
};
use crate::{
    CodeModeToolPolicy, SessionEnvironment, TextPins, Tool, ToolDefinition, ToolRecovery,
    code_mode_description::ExecLayout, effects::EffectGate, embedded::CodeModeHost, hold::Holds,
    wrap::LayeredTool,
};
#[cfg(not(target_family = "wasm"))]
use crate::{
    WorkspaceTools,
    embedded::{HandCalls, HostFuture},
    wrap::WrappedProvider,
};

#[cfg(not(target_family = "wasm"))]
type Nested<'a> = HostFuture<'a, Option<crate::ToolOutput>>;

#[cfg(not(target_family = "wasm"))]
pub type ProviderGate =
    Arc<dyn for<'a> Fn(&'a str, &'a str, Nested<'a>) -> Nested<'a> + Send + Sync>;

#[derive(Clone)]
pub(crate) struct RegisteredTool {
    pub(crate) handler: Arc<dyn Tool>,
    pub(crate) exposure: Option<ToolExposure>,
}

pub trait ToolSource: Sized {
    #[doc(hidden)]
    fn install(self, builder: ToolsBuilder) -> ToolsBuilder;
}

impl<T: Tool + 'static> ToolSource for T {
    fn install(self, builder: ToolsBuilder) -> ToolsBuilder {
        builder.tool(self)
    }
}

#[cfg(not(target_family = "wasm"))]
impl ToolSource for WorkspaceTools {
    fn install(self, mut builder: ToolsBuilder) -> ToolsBuilder {
        if builder.tools.native.workspace_tools.is_some() {
            builder.duplicate_workspace = true;
        }
        builder.tools.workspace = true;
        builder.tools.native.workspace_tools = Some(self);
        builder
    }
}

#[cfg(not(target_family = "wasm"))]
pub trait RemoteRunnerTools: Sized {
    #[doc(hidden)]
    fn namespace(&self) -> Option<Arc<str>>;
    #[doc(hidden)]
    fn advertised_workspace(&self) -> Option<PathBuf>;
    #[doc(hidden)]
    fn into_catalog(self) -> Arc<dyn RemoteRunnerCatalog>;
}

#[cfg(not(target_family = "wasm"))]
pub trait AttachTarget {
    type Connector;
    #[doc(hidden)]
    fn connect_tools(self, tools: Tools) -> Self::Connector;
}

static CODE_MODE_HOSTS: AtomicBool = AtomicBool::new(false);

pub(crate) fn code_mode_hosts() -> bool {
    CODE_MODE_HOSTS.load(Ordering::Relaxed)
}

#[cfg(not(target_family = "wasm"))]
#[derive(Clone, Default)]
pub(crate) struct NativeTools {
    pub(crate) working_directory: Option<Arc<str>>,
    pub(crate) default_shell: Option<Arc<str>>,
    pub(crate) process_environment: Arc<Vec<(OsString, OsString)>>,
    pub(crate) session: Option<SessionEnvironment>,
    pub(crate) backend: Option<Arc<str>>,
    pub(crate) remote_http_client: Option<nanocode_http::Client>,
    pub(crate) provider_direct: Vec<Arc<dyn Tool>>,
    pub(crate) providers: Vec<Arc<dyn DynamicToolProvider>>,
    pub(crate) attachable_providers: Vec<Arc<dyn Any + Send + Sync>>,
    pub(crate) workspace_tools: Option<WorkspaceTools>,
    pub(crate) remote_runners: Vec<RemoteRoute>,
    pub(crate) process_route_store: Option<Arc<dyn ProcessRouteStore>>,
    pub(crate) runner_pool: Option<RunnerRouting>,
    pub(crate) code_mode_executors: Option<CodeModeExecutors>,
    pub(crate) hand_calls: Option<Arc<dyn HandCalls>>,
    pub(crate) hand_authorizer: Option<Arc<dyn HandAuthorizer>>,
    pub(crate) cell_journals: Option<CellJournals>,
    pub(crate) nested_call_limit: Option<usize>,
    pub(crate) without_escalation: bool,
    pub(crate) cell_guard: Option<CellGuard>,
    pub(crate) deferred_tools_guidance_enabled: bool,
    pub(crate) excluded_code_tools: HashSet<String>,
}

#[derive(Clone, Default)]
pub(crate) struct CodeModeConfig {
    pub(crate) cell_yield: Option<Duration>,
    pub(crate) exec_yield: Option<Duration>,
    pub(crate) output_budget: Option<usize>,
    pub(crate) embedded_host: Option<Arc<dyn CodeModeHost>>,
    pub(crate) embedded_session_id: Option<Arc<str>>,
    pub(crate) code_mode_policies: Vec<Arc<dyn CodeModeToolPolicy>>,
    pub(crate) recovery: Option<Arc<dyn ToolRecovery>>,
    pub(crate) effect_gate: Option<Arc<dyn EffectGate>>,
    pub(crate) holds: Option<Holds>,
    pub(crate) tool_settings: ToolSettings,
    pub(crate) brief_code_tools: Arc<[String]>,
    pub(crate) full_code_tools: Option<Arc<[String]>>,
    pub(crate) direct_code_tools: Arc<[String]>,
    pub(crate) prefer_direct: bool,
    pub(crate) code_tools_layout: ExecLayout,
    pub(crate) text_pins: Option<Arc<dyn TextPins>>,
}

#[derive(Clone)]
pub struct Tools {
    exposure: ToolExposure,
    builtin_names: Arc<[Box<str>]>,
    workspace: bool,
    web_search: bool,
    image_generation: bool,
    pub(crate) full_exec_description: bool,
    background_jobs: bool,
    pub(crate) registered: Vec<RegisteredTool>,
    pub(crate) config: CodeModeConfig,
    #[cfg(not(target_family = "wasm"))]
    pub(crate) native: NativeTools,
}

impl Default for Tools {
    fn default() -> Self {
        Self {
            exposure: ToolExposure::default(),
            builtin_names: Arc::from([]),
            workspace: true,
            web_search: true,
            image_generation: true,
            full_exec_description: true,
            background_jobs: true,
            registered: Vec::new(),
            config: CodeModeConfig::default(),
            #[cfg(not(target_family = "wasm"))]
            native: NativeTools::default(),
        }
    }
}

impl fmt::Debug for Tools {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = formatter.debug_struct("Tools");
        debug
            .field("exposure", &self.exposure)
            .field("workspace", &self.workspace)
            .field("web_search", &self.web_search)
            .field("image_generation", &self.image_generation);
        #[cfg(not(target_family = "wasm"))]
        debug
            .field("working_directory", &self.native.working_directory)
            .field("default_shell", &self.native.default_shell)
            .field(
                "process_environment_count",
                &self.native.process_environment.len(),
            )
            .field(
                "remote_http_client_configured",
                &self.native.remote_http_client.is_some(),
            );
        debug.field(
            "registered",
            &self
                .registered
                .iter()
                .map(|tool| tool.handler.definition().name().to_owned())
                .collect::<Vec<_>>(),
        );
        #[cfg(not(target_family = "wasm"))]
        debug
            .field(
                "provider_direct",
                &self
                    .native
                    .provider_direct
                    .iter()
                    .map(|tool| tool.definition().name().to_owned())
                    .collect::<Vec<_>>(),
            )
            .field("provider_count", &self.native.providers.len())
            .field(
                "attachment_mcp_count",
                &self.native.attachable_providers.len(),
            )
            .field(
                "workspace_tools_configured",
                &self.native.workspace_tools.is_some(),
            );
        debug.finish()
    }
}

impl Tools {
    pub fn with_builtin_names(
        self,
        names: impl IntoIterator<Item = impl Into<Box<str>>>,
    ) -> Result<Self, ToolsBuildError> {
        let mut builder = self.into_builder();
        builder.tools.builtin_names = names.into_iter().map(Into::into).collect();
        builder.build()
    }

    #[cfg(not(target_family = "wasm"))]
    pub const fn workspace_source(&self) -> Option<&WorkspaceTools> {
        self.native.workspace_tools.as_ref()
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn with_workspace_source(mut self, source: WorkspaceTools) -> Self {
        self.native.workspace_tools = Some(source);
        self
    }

    #[must_use]
    pub fn with_code_mode_policy(mut self, policy: Arc<dyn CodeModeToolPolicy>) -> Self {
        if !self
            .config
            .code_mode_policies
            .iter()
            .any(|existing| Arc::ptr_eq(existing, &policy))
        {
            self.config.code_mode_policies.push(policy);
        }
        self
    }

    #[must_use]
    pub fn code_mode_policies(&self) -> Vec<Arc<dyn CodeModeToolPolicy>> {
        #[cfg_attr(target_family = "wasm", allow(unused_mut))]
        let mut policies = self.config.code_mode_policies.clone();
        #[cfg(not(target_family = "wasm"))]
        if let Some(policy) = self
            .native
            .workspace_tools
            .as_ref()
            .and_then(WorkspaceTools::code_mode_policy)
            && !policies
                .iter()
                .any(|existing| Arc::ptr_eq(existing, &policy))
        {
            policies.push(policy);
        }
        policies
    }

    #[must_use]
    pub fn has_code_mode_host(&self) -> bool {
        self.embedded().is_some()
    }

    pub(crate) fn embedded(&self) -> Option<&Arc<dyn CodeModeHost>> {
        self.config
            .embedded_host
            .as_ref()
            .filter(|_| code_mode_hosts())
    }

    #[must_use]
    pub fn hand_working_directory(&self, session_id: &str) -> Option<String> {
        self.embedded()?.working_directory(session_id)
    }

    #[must_use]
    pub fn hand_environment(&self, session_id: &str) -> Option<HandEnvironment> {
        self.embedded()?.environment(session_id)
    }

    #[must_use]
    pub const fn cell_yield(&self) -> Option<Duration> {
        self.config.cell_yield
    }

    #[must_use]
    pub const fn exec_yield(&self) -> Option<Duration> {
        match self.config.cell_yield {
            Some(after) => Some(after),
            None => self.config.exec_yield,
        }
    }

    #[must_use]
    pub const fn with_exec_yield(mut self, after: Duration) -> Self {
        self.config.exec_yield = Some(after);
        self
    }

    #[must_use]
    pub const fn output_budget(&self) -> Option<usize> {
        self.config.output_budget
    }

    #[must_use]
    pub const fn with_output_budget(mut self, tokens: usize) -> Self {
        self.config.output_budget = Some(tokens);
        self
    }

    #[must_use]
    pub const fn with_full_exec_description(mut self) -> Self {
        self.full_exec_description = true;
        self
    }

    #[must_use]
    pub const fn with_background_jobs(mut self, enabled: bool) -> Self {
        self.background_jobs = enabled;
        self
    }

    #[must_use]
    pub const fn background_jobs_enabled(&self) -> bool {
        self.background_jobs
    }

    #[must_use]
    pub fn code_mode_host(mut self, host: impl CodeModeHost) -> Self {
        CODE_MODE_HOSTS.store(true, Ordering::Relaxed);
        self.config.embedded_host = Some(Arc::new(host));
        self
    }

    #[must_use]
    pub fn builder() -> ToolsBuilder {
        ToolsBuilder::default()
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn with_runner_pool(mut self, pool: impl Into<RunnerRouting>) -> Self {
        let pool = pool.into();
        if self.native.code_mode_executors.is_none() {
            self.native.code_mode_executors = pool.code_mode_executors().cloned();
        }
        self.native.runner_pool = Some(pool);
        self
    }

    #[cfg(not(target_family = "wasm"))]
    #[must_use]
    pub fn with_code_mode_executors(mut self, executors: CodeModeExecutors) -> Self {
        self.native.code_mode_executors = Some(executors);
        self
    }

    #[cfg(not(target_family = "wasm"))]
    #[must_use]
    pub const fn code_mode_executors(&self) -> Option<&CodeModeExecutors> {
        self.native.code_mode_executors.as_ref()
    }

    #[cfg(not(target_family = "wasm"))]
    #[must_use]
    pub fn with_cell_journals(mut self, journals: CellJournals) -> Self {
        self.native.cell_journals = Some(journals);
        self
    }

    #[cfg(not(target_family = "wasm"))]
    #[must_use]
    pub const fn cell_journals(&self) -> Option<&CellJournals> {
        self.native.cell_journals.as_ref()
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn with_process_route_store(self, store: Arc<dyn ProcessRouteStore>) -> Self {
        self.into_builder().process_route_store(store).tools
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn with_default_process_route_store(mut self, store: Arc<dyn ProcessRouteStore>) -> Self {
        self.native.process_route_store.get_or_insert(store);
        self
    }

    #[must_use]
    pub fn with_default_effect_gate(mut self, gate: Arc<dyn EffectGate>) -> Self {
        self.config.effect_gate.get_or_insert(gate);
        self
    }

    #[must_use]
    pub fn with_tool_recovery(mut self, recovery: Arc<dyn ToolRecovery>) -> Self {
        self.config.recovery = Some(recovery);
        self
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn attach<T: AttachTarget>(self, target: T) -> T::Connector {
        target.connect_tools(self)
    }

    #[doc(hidden)]
    pub fn registered_tools(&self) -> impl Iterator<Item = &Arc<dyn Tool>> {
        self.registered.iter().map(|registered| &registered.handler)
    }

    #[doc(hidden)]
    #[cfg(not(target_family = "wasm"))]
    pub fn attachable_providers(&self) -> &[Arc<dyn Any + Send + Sync>] {
        &self.native.attachable_providers
    }

    #[doc(hidden)]
    #[cfg(not(target_family = "wasm"))]
    pub fn providers(&self) -> &[Arc<dyn DynamicToolProvider>] {
        &self.native.providers
    }

    #[must_use]
    pub const fn into_builder(self) -> ToolsBuilder {
        ToolsBuilder {
            tools: self,
            duplicate_workspace: false,
        }
    }

    #[must_use]
    pub const fn exposure(&self) -> ToolExposure {
        self.exposure
    }

    pub(crate) fn recovery(&self) -> Option<Arc<dyn ToolRecovery>> {
        self.config.recovery.clone()
    }

    pub(crate) fn effect_gate(&self) -> Option<Arc<dyn EffectGate>> {
        self.config.effect_gate.clone()
    }

    pub(crate) fn holds(&self) -> Option<Holds> {
        self.config.holds.clone()
    }

    pub(crate) const fn tool_settings(&self) -> ToolSettings {
        self.config.tool_settings
    }

    #[must_use]
    pub const fn workspace_enabled(&self) -> bool {
        self.workspace
    }

    #[must_use]
    pub const fn web_search_enabled(&self) -> bool {
        self.web_search
    }

    #[must_use]
    pub const fn image_generation_enabled(&self) -> bool {
        self.image_generation
    }

    #[must_use]
    #[cfg_attr(target_family = "wasm", allow(unused_mut))]
    pub fn for_backend(mut self, session_id: &str, backend: &str) -> Self {
        if let Some(host) = self.embedded() {
            host.bind_session(session_id, backend);
        }
        #[cfg(not(target_family = "wasm"))]
        if self
            .native
            .session
            .as_ref()
            .is_some_and(|session| session.session_id() == session_id)
        {
            self.native.backend = Some(Arc::from(backend));
        } else if let Some(executors) = &self.native.code_mode_executors {
            executors.bind_session(session_id, backend);
        }
        self
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn backend(&self) -> Option<&str> {
        self.native.backend.as_deref()
    }

    #[must_use]
    #[cfg(not(target_family = "wasm"))]
    pub fn excluding_code_tools(mut self, names: impl IntoIterator<Item = String>) -> Self {
        self.native.excluded_code_tools.extend(names);
        self
    }

    #[must_use]
    pub fn brief_code_tools(mut self, names: impl IntoIterator<Item = String>) -> Self {
        self.config.brief_code_tools = names.into_iter().collect();
        self
    }

    #[must_use]
    pub fn full_code_tools(mut self, names: impl IntoIterator<Item = String>) -> Self {
        self.config.full_code_tools = Some(names.into_iter().collect());
        self
    }

    #[must_use]
    pub fn direct_code_tools(mut self, names: impl IntoIterator<Item = String>) -> Self {
        self.config.direct_code_tools = names.into_iter().collect();
        self
    }

    #[must_use]
    pub fn with_direct_code_fallback(mut self, names: impl IntoIterator<Item = String>) -> Self {
        self.config.direct_code_tools = self
            .config
            .direct_code_tools
            .iter()
            .cloned()
            .chain(names)
            .collect();
        self.config.prefer_direct = true;
        self
    }

    pub(crate) fn prefers_direct(&self) -> bool {
        self.config.prefer_direct
            && !crate::sim::mutated(crate::sim::Mutation::DirectFallbackDisabled)
    }

    #[must_use]
    pub fn code_tools_heading(mut self, heading: impl Into<Arc<str>>) -> Self {
        self.config.code_tools_layout.heading = Some(heading.into());
        self
    }

    #[must_use]
    pub fn undeclared_code_tools(mut self, names: impl IntoIterator<Item = String>) -> Self {
        self.config.code_tools_layout.undeclared = names.into_iter().collect();
        self
    }

    #[must_use]
    pub const fn headless_exec_description(mut self, headless: bool) -> Self {
        self.config.code_tools_layout.headless = headless;
        self
    }

    #[must_use]
    pub const fn omit_copy_in_exec_description(mut self, omit: bool) -> Self {
        self.config.code_tools_layout.omit_copy = omit;
        self
    }

    #[must_use]
    pub fn with_descriptions(mut self, descriptions: &HashMap<String, String>) -> Self {
        for registered in &mut self.registered {
            let definition = registered.handler.definition();
            if let Some(description) = descriptions.get(definition.name())
                && description.as_str() != definition.description()
            {
                registered.handler = LayeredTool::described(
                    Arc::clone(&registered.handler),
                    Arc::from(description.as_str()),
                );
            }
        }
        self
    }

    #[must_use]
    pub fn with_text_pins(mut self, pins: Arc<dyn TextPins>) -> Self {
        self.config.text_pins = Some(pins);
        self
    }

    #[must_use]
    pub fn for_session(mut self, session: &SessionEnvironment) -> Self {
        self.config.embedded_session_id = Some(Arc::from(session.session_id()));
        if let Some(host) = self.embedded() {
            host.link_session(session.session_id(), session.root_session_id());
        }
        #[cfg(not(target_family = "wasm"))]
        {
            for (name, value) in session.os_variables() {
                self.insert_process_environment(name, value);
            }
            self.native.session = Some(session.clone());
        }
        self
    }

    #[must_use]
    #[cfg(not(target_family = "wasm"))]
    pub const fn session(&self) -> Option<&SessionEnvironment> {
        self.native.session.as_ref()
    }

    #[doc(hidden)]
    #[cfg(not(target_family = "wasm"))]
    pub fn process_environment(&self) -> Arc<Vec<(OsString, OsString)>> {
        Arc::clone(&self.native.process_environment)
    }

    #[cfg(not(target_family = "wasm"))]
    fn insert_process_environment(&mut self, name: OsString, value: OsString) {
        let environment = Arc::make_mut(&mut self.native.process_environment);
        environment.retain(|(candidate, _)| candidate != &name);
        environment.push((name, value));
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn remote_http_client(&self) -> Option<nanocode_http::Client> {
        self.native.remote_http_client.clone()
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn start_providers(&self) {
        for provider in &self.native.providers {
            if let Some(session) = &self.native.session {
                provider.bind_session(session);
            }
            provider.start();
        }
    }

    #[cfg(target_family = "wasm")]
    pub const fn start_providers(&self) {}

    #[must_use]
    #[cfg(not(target_family = "wasm"))]
    pub fn catalog_revision(&self) -> Option<Vec<u64>> {
        self.native
            .runner_pool
            .iter()
            .map(RunnerRouting::catalog_revision)
            .chain(
                self.native
                    .providers
                    .iter()
                    .map(|provider| provider.catalog_revision()),
            )
            .chain(self.embedded_catalog_revision())
            .collect()
    }

    #[must_use]
    #[cfg(target_family = "wasm")]
    pub fn catalog_revision(&self) -> Option<Vec<u64>> {
        self.embedded_catalog_revision().into_iter().collect()
    }

    fn embedded_catalog_revision(&self) -> Option<Option<u64>> {
        let host = self.embedded()?;
        Some(
            self.config
                .embedded_session_id
                .as_deref()
                .and_then(|session_id| {
                    let definitions = host.tool_definitions(session_id).ok()?;
                    let encoded = serde_json::to_vec(&definitions).ok()?;
                    let mut hasher = std::hash::DefaultHasher::new();
                    std::hash::Hash::hash(&encoded, &mut hasher);
                    Some(std::hash::Hasher::finish(&hasher))
                }),
        )
    }

    #[must_use]
    #[cfg(not(target_family = "wasm"))]
    pub fn has_dynamic_providers(&self) -> bool {
        !self.native.providers.is_empty() || self.native.runner_pool.is_some()
    }

    #[doc(hidden)]
    #[cfg(not(target_family = "wasm"))]
    pub fn has_unattachable_provider(&self) -> bool {
        self.native.providers.len() != self.native.attachable_providers.len()
    }
}

#[derive(Default)]
pub struct ToolsBuilder {
    tools: Tools,
    duplicate_workspace: bool,
}

impl ToolsBuilder {
    #[must_use]
    pub fn brief_code_tools(mut self, names: impl IntoIterator<Item = String>) -> Self {
        self.tools = self.tools.brief_code_tools(names);
        self
    }

    #[must_use]
    pub fn full_code_tools(mut self, names: impl IntoIterator<Item = String>) -> Self {
        self.tools = self.tools.full_code_tools(names);
        self
    }

    #[must_use]
    pub fn direct_code_tools(mut self, names: impl IntoIterator<Item = String>) -> Self {
        self.tools = self.tools.direct_code_tools(names);
        self
    }

    #[must_use]
    pub fn code_tools_heading(mut self, heading: impl Into<Arc<str>>) -> Self {
        self.tools = self.tools.code_tools_heading(heading);
        self
    }

    #[must_use]
    pub fn undeclared_code_tools(mut self, names: impl IntoIterator<Item = String>) -> Self {
        self.tools = self.tools.undeclared_code_tools(names);
        self
    }

    #[must_use]
    pub fn with_descriptions(mut self, descriptions: &HashMap<String, String>) -> Self {
        self.tools = self.tools.with_descriptions(descriptions);
        self
    }

    #[must_use]
    pub fn text_pins(mut self, pins: Arc<dyn TextPins>) -> Self {
        self.tools = self.tools.with_text_pins(pins);
        self
    }

    #[must_use]
    pub fn code_mode_host(mut self, host: impl CodeModeHost) -> Self {
        self.tools = self.tools.code_mode_host(host);
        self
    }

    #[must_use]
    #[allow(clippy::should_implement_trait)]
    pub fn add<S: ToolSource>(self, source: S) -> Self {
        source.install(self)
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn runner_pool(mut self, pool: impl Into<RunnerRouting>) -> Self {
        self.tools = self.tools.with_runner_pool(pool);
        self
    }

    #[cfg(not(target_family = "wasm"))]
    #[must_use]
    pub fn code_mode_executors(mut self, executors: CodeModeExecutors) -> Self {
        self.tools.native.code_mode_executors = Some(executors);
        self
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn process_route_store(mut self, store: Arc<dyn ProcessRouteStore>) -> Self {
        self.tools.native.process_route_store = Some(store);
        self
    }

    #[cfg(not(target_family = "wasm"))]
    #[must_use]
    pub fn cell_journals(mut self, journals: CellJournals) -> Self {
        self.tools.native.cell_journals = Some(journals);
        self
    }

    #[cfg(not(target_family = "wasm"))]
    #[must_use]
    pub const fn without_escalation(mut self) -> Self {
        self.tools.native.without_escalation = true;
        self
    }

    #[cfg(not(target_family = "wasm"))]
    #[must_use]
    pub const fn nested_call_limit(mut self, limit: usize) -> Self {
        self.tools.native.nested_call_limit = Some(limit);
        self
    }

    #[must_use]
    pub const fn cell_yield(mut self, after: Duration) -> Self {
        self.tools.config.cell_yield = Some(after);
        self
    }

    #[cfg(not(target_family = "wasm"))]
    #[must_use]
    pub const fn cell_guard(mut self, guard: CellGuard) -> Self {
        self.tools.native.cell_guard = Some(guard);
        self
    }

    #[cfg(not(target_family = "wasm"))]
    #[must_use]
    pub fn hand_calls(mut self, calls: Arc<dyn HandCalls>) -> Self {
        self.tools.native.hand_calls = Some(calls);
        self
    }

    #[cfg(not(target_family = "wasm"))]
    #[must_use]
    pub fn hand_authorizer(mut self, authorizer: Arc<dyn HandAuthorizer>) -> Self {
        self.tools.native.hand_authorizer = Some(authorizer);
        self
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn remote_runner_discovered<R: RemoteRunnerTools>(
        self,
        tools: R,
        mode: RemoteMode,
    ) -> Result<Self, AttachmentError> {
        let workspace = tools.advertised_workspace().ok_or_else(|| {
            AttachmentError::Catalog(
                "runner did not advertise a workspace; supply an explicit workspace override"
                    .into(),
            )
        })?;
        self.remote_runner(tools, workspace, mode)
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn remote_runner<R: RemoteRunnerTools>(
        mut self,
        tools: R,
        workspace: impl Into<PathBuf>,
        mode: RemoteMode,
    ) -> Result<Self, AttachmentError> {
        let workspace = workspace.into();
        let Some(namespace) = tools.namespace().filter(|_| workspace.is_absolute()) else {
            return Err(AttachmentError::Catalog(
                "remote routing requires an absolute workspace and nonempty catalog".into(),
            ));
        };
        if self.tools.native.remote_runners.iter().any(|route| {
            route.namespace == namespace
                || route.mode == RemoteMode::Replace
                || mode == RemoteMode::Replace
        }) {
            return Err(AttachmentError::Catalog(
                "duplicate runner or replacement mixed with other runners".into(),
            ));
        }
        self.tools.workspace = true;
        if mode == RemoteMode::Replace {
            self.tools.native.working_directory = Some(Arc::from(format!("/{namespace}")));
        }
        self.tools.native.remote_runners.push(RemoteRoute {
            tools: tools.into_catalog(),
            namespace,
            workspace,
            mode,
        });
        Ok(self)
    }

    #[must_use]
    pub const fn exposure(mut self, exposure: ToolExposure) -> Self {
        self.tools.exposure = exposure;
        self
    }

    #[must_use]
    pub const fn without_defaults(mut self) -> Self {
        self.tools.workspace = false;
        self.tools.web_search = false;
        self.tools.image_generation = false;
        self
    }

    #[must_use]
    #[cfg(not(target_family = "wasm"))]
    #[allow(clippy::missing_const_for_fn)]
    pub fn workspace(mut self, enabled: bool) -> Self {
        self.tools.workspace = enabled;
        if !enabled {
            self.tools.native.workspace_tools = None;
        }
        self
    }

    #[must_use]
    #[cfg(target_family = "wasm")]
    pub const fn workspace(mut self, enabled: bool) -> Self {
        self.tools.workspace = enabled;
        self
    }

    #[must_use]
    pub const fn web_search(mut self, enabled: bool) -> Self {
        self.tools.web_search = enabled;
        self
    }

    #[must_use]
    pub const fn image_generation(mut self, enabled: bool) -> Self {
        self.tools.image_generation = enabled;
        self
    }

    #[must_use]
    #[cfg(not(target_family = "wasm"))]
    pub fn working_directory(mut self, directory: impl Into<Arc<str>>) -> Self {
        self.tools.native.working_directory = Some(directory.into());
        self
    }

    #[must_use]
    #[cfg(not(target_family = "wasm"))]
    pub fn default_shell(mut self, shell: impl Into<Arc<str>>) -> Self {
        self.tools.native.default_shell = Some(shell.into());
        self
    }

    #[must_use]
    #[cfg(not(target_family = "wasm"))]
    pub fn process_environment<I, K, V>(mut self, variables: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<OsString>,
        V: Into<OsString>,
    {
        for (name, value) in variables {
            self.tools
                .insert_process_environment(name.into(), value.into());
        }
        self
    }

    #[must_use]
    #[cfg(not(target_family = "wasm"))]
    pub fn remote_http_client(mut self, client: nanocode_http::Client) -> Self {
        self.tools.native.remote_http_client = Some(client);
        self
    }

    #[must_use]
    pub fn tool<T: Tool + 'static>(mut self, tool: T) -> Self {
        self.tools.registered.push(RegisteredTool {
            handler: Arc::new(tool),
            exposure: None,
        });
        self
    }

    #[must_use]
    pub fn tool_recovery(mut self, recovery: Arc<dyn ToolRecovery>) -> Self {
        self.tools.config.recovery = Some(recovery);
        self
    }

    #[must_use]
    pub fn effect_gate(mut self, gate: Arc<dyn EffectGate>) -> Self {
        self.tools.config.effect_gate = Some(gate);
        self
    }

    #[must_use]
    pub fn holds(mut self, holds: Holds) -> Self {
        self.tools.config.holds = Some(holds);
        self
    }

    #[must_use]
    pub const fn tool_settings(mut self, tool_settings: ToolSettings) -> Self {
        self.tools.config.tool_settings = tool_settings;
        self
    }

    #[must_use]
    pub fn tool_with_exposure<T: Tool + 'static>(
        mut self,
        tool: T,
        exposure: ToolExposure,
    ) -> Self {
        self.tools.registered.push(RegisteredTool {
            handler: Arc::new(tool),
            exposure: Some(exposure),
        });
        self
    }

    #[doc(hidden)]
    #[must_use]
    #[cfg(not(target_family = "wasm"))]
    pub fn attachable_provider<P: DynamicToolProvider + 'static>(
        mut self,
        provider: Arc<P>,
    ) -> Self {
        self.tools
            .native
            .providers
            .push(Arc::clone(&provider) as Arc<dyn DynamicToolProvider>);
        self.tools.native.attachable_providers.push(provider);
        self.refresh_provider_direct();
        self
    }

    #[must_use]
    #[cfg(not(target_family = "wasm"))]
    pub fn provider<P: DynamicToolProvider + 'static>(self, provider: P) -> Self {
        self.shared_provider(Arc::new(provider))
    }

    #[must_use]
    #[cfg(not(target_family = "wasm"))]
    pub fn shared_provider(mut self, provider: Arc<dyn DynamicToolProvider>) -> Self {
        self.tools.native.providers.push(provider);
        self.refresh_provider_direct();
        self
    }

    #[must_use]
    #[cfg(not(target_family = "wasm"))]
    pub fn gate_providers(mut self, gate: &ProviderGate) -> Self {
        self.tools.native.providers = std::mem::take(&mut self.tools.native.providers)
            .into_iter()
            .map(|inner| WrappedProvider::gated(inner, Arc::clone(gate)))
            .collect();
        self.refresh_provider_direct();
        self
    }

    #[allow(unused_mut)]
    pub fn build(mut self) -> Result<Tools, ToolsBuildError> {
        if self.duplicate_workspace {
            return Err(ToolsBuildError::DuplicateSource("workspace"));
        }
        #[cfg(not(target_family = "wasm"))]
        {
            self.refresh_provider_direct();
            if self
                .tools
                .native
                .working_directory
                .as_deref()
                .is_some_and(|directory| directory.trim().is_empty())
            {
                return Err(ToolsBuildError::EmptyWorkingDirectory);
            }
            if self
                .tools
                .native
                .default_shell
                .as_deref()
                .is_some_and(|shell| shell.trim().is_empty())
            {
                return Err(ToolsBuildError::EmptyDefaultShell);
            }
        }
        let registered: Vec<_> = self
            .tools
            .registered
            .iter()
            .map(|tool| tool.handler.definition())
            .collect();
        #[cfg(not(target_family = "wasm"))]
        let provider_direct: Vec<_> = self
            .tools
            .native
            .provider_direct
            .iter()
            .map(|tool| tool.definition())
            .collect();
        #[cfg(not(target_family = "wasm"))]
        let provided: Vec<_> = self
            .tools
            .native
            .providers
            .iter()
            .flat_map(|provider| provider.available_definitions())
            .collect();
        let mut names = HashSet::with_capacity(registered.len());
        let mut code_mode_names = HashMap::new();
        if self.tools.exposure.is_available_in_code_mode() {
            for name in self.tools.builtin_names.iter().map(AsRef::as_ref) {
                insert_code_mode_name(&mut code_mode_names, name)?;
            }
        }
        for (tool, definition) in self.tools.registered.iter().zip(&registered) {
            let exposure = tool.exposure.unwrap_or_else(|| self.tools.exposure());
            validate_definition(
                definition,
                &self.tools.builtin_names,
                &mut names,
                &mut code_mode_names,
                exposure == ToolExposure::Hidden,
                true,
                exposure.is_available_in_code_mode(),
            )?;
        }
        #[cfg(not(target_family = "wasm"))]
        {
            for definition in &provider_direct {
                validate_definition(
                    definition,
                    &self.tools.builtin_names,
                    &mut names,
                    &mut code_mode_names,
                    false,
                    false,
                    self.tools.exposure.is_available_in_code_mode(),
                )?;
            }
            for definition in &provided {
                validate_definition(
                    definition,
                    &self.tools.builtin_names,
                    &mut names,
                    &mut code_mode_names,
                    false,
                    true,
                    true,
                )?;
            }
        }
        Ok(self.tools)
    }

    #[cfg(not(target_family = "wasm"))]
    fn refresh_provider_direct(&mut self) {
        self.tools.native.deferred_tools_guidance_enabled =
            self.tools.native.providers.iter().any(|provider| {
                provider
                    .direct_tools()
                    .iter()
                    .any(|tool| matches!(tool.definition(), ToolDefinition::ToolSearch { .. }))
            });
        self.tools.native.provider_direct = self
            .tools
            .native
            .providers
            .iter()
            .flat_map(|provider| provider.direct_tools_for_exposure(self.tools.exposure))
            .collect();
    }
}

fn validate_definition<'a>(
    definition: &'a ToolDefinition,
    builtins: &[Box<str>],
    names: &mut HashSet<&'a str>,
    code_mode_names: &mut HashMap<Cow<'a, str>, &'a str>,
    hidden: bool,
    reserve_tool_search: bool,
    in_code_mode: bool,
) -> Result<(), ToolsBuildError> {
    let name = definition.name();
    let is_tool_search = matches!(definition, ToolDefinition::ToolSearch { .. });
    if hidden {
        if name.is_empty() {
            return Err(ToolsBuildError::EmptyName);
        }
    } else {
        if name.is_empty() {
            return Err(ToolsBuildError::EmptyName);
        }
        if !valid_public_tool_name_grammar(name) && !(is_tool_search && name == "tool_search") {
            return Err(ToolsBuildError::InvalidPublicName(name.into()));
        }
    }
    if host_owned_name(name) || (reserve_tool_search && name == "tool_search" && !is_tool_search) {
        return Err(ToolsBuildError::ReservedName(name.into()));
    }
    if builtins.iter().any(|builtin| builtin.as_ref() == name) {
        return Err(ToolsBuildError::BuiltInName(name.into()));
    }
    if !names.insert(name) {
        return Err(ToolsBuildError::DuplicateName(name.into()));
    }
    if in_code_mode && !is_tool_search {
        insert_code_mode_name(code_mode_names, name)?;
    }
    Ok(())
}

#[cfg(not(target_family = "wasm"))]
#[derive(Debug)]
pub enum PublicToolCatalogError {
    InvalidName(Box<str>),
    NormalizedNameCollision {
        first: Box<str>,
        second: Box<str>,
        normalized: Box<str>,
    },
}

#[cfg(not(target_family = "wasm"))]
impl fmt::Display for PublicToolCatalogError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName(value) => write!(formatter, "invalid public tool name `{value}`"),
            Self::NormalizedNameCollision {
                first,
                second,
                normalized,
            } => write!(
                formatter,
                "public tool names `{first}` and `{second}` both normalize to Code Mode name `{normalized}`"
            ),
        }
    }
}

#[cfg(not(target_family = "wasm"))]
impl std::error::Error for PublicToolCatalogError {}

#[cfg(not(target_family = "wasm"))]
pub fn validate_public_tool_catalog_names<'a>(
    names: impl IntoIterator<Item = &'a str>,
) -> Result<(), PublicToolCatalogError> {
    let mut normalized_names = HashMap::new();
    for name in names {
        if !valid_public_tool_name_grammar(name) || matches!(name, "exec" | "tool_search" | "wait")
        {
            return Err(PublicToolCatalogError::InvalidName(name.into()));
        }
        let normalized = normalize_public_tool_name(name);
        if let Some(first) = normalized_names.insert(normalized.clone(), name.to_owned()) {
            return Err(PublicToolCatalogError::NormalizedNameCollision {
                first: first.into(),
                second: name.into(),
                normalized: normalized.into(),
            });
        }
    }
    Ok(())
}

fn valid_public_tool_name_grammar(name: &str) -> bool {
    name.len() <= 128
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'-'))
}

fn insert_code_mode_name<'a>(
    names: &mut HashMap<Cow<'a, str>, &'a str>,
    name: &'a str,
) -> Result<(), ToolsBuildError> {
    let normalized = if name.chars().enumerate().all(|(index, ch)| {
        ch == '_'
            || ch == '$'
            || if index == 0 {
                ch.is_ascii_alphabetic()
            } else {
                ch.is_ascii_alphanumeric()
            }
    }) {
        Cow::Borrowed(name)
    } else {
        Cow::Owned(normalize_public_tool_name(name))
    };
    if let Some(first) = names.get(&normalized) {
        return Err(ToolsBuildError::NormalizedNameCollision {
            first: (*first).into(),
            second: name.into(),
            normalized: normalized.into(),
        });
    }
    names.insert(normalized, name);
    Ok(())
}

pub fn normalize_public_tool_name(name: &str) -> String {
    crate::code_mode_description::normalize_identifier(name)
}

impl nanocode_tools::ToolCollection for Tools {
    type Error = ToolsBuildError;

    fn add_shared_tool(self, tool: Arc<dyn Tool>) -> Result<Self, Self::Error> {
        self.add_shared_tools([tool])
    }

    fn add_shared_tools(
        self,
        tools: impl IntoIterator<Item = Arc<dyn Tool>>,
    ) -> Result<Self, Self::Error> {
        let pins = self.config.text_pins.clone();
        let mut builder = self.into_builder();
        builder
            .tools
            .registered
            .extend(tools.into_iter().map(|tool| RegisteredTool {
                handler: match &pins {
                    Some(pins) => crate::pins::pin_tool(pins.as_ref(), tool),
                    None => tool,
                },
                exposure: None,
            }));
        builder.build()
    }
}
