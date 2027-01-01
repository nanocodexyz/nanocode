use crate::driver::{Driver, Spend, unsupported};
use crate::durability::{FAMILY, FreehandCheckpoint, FreehandCheckpointFormat};
use crate::extract::FreehandExtract;
use crate::fold::FreehandFold;
use crate::tools::{HAND_TOOLS, local_tools};
use crate::wire::{Endpoints, Wire};
use nanocode_agent_config::HarnessRequest;
use nanocode_agent_config::configuration::{
    AgentResult, BuiltinFormats, HostServices, RuntimeBackend, RuntimeRequest,
};
use nanocode_agent_core::{
    Agent, AgentHandle, BackendId, ForkRequest, HarnessFamily, Lineage, ModelSelection,
    NanocodeError, Origin, Result, SpawnOptions, Thinking, UsdAmount,
    backend::{AgentFactory, BackendFuture, BackendRuntime},
    events::AgentEvents,
};
use nanocode_durability::facts::fold_facts;
use nanocode_durability::{CheckpointFormat, agent_error};
use nanocode_http::layer::Sender;
use nanocode_model_wire::anthropic::AnthropicEndpoint;
use nanocode_model_wire::google::GoogleEndpoint;
use nanocode_model_wire::openai::OpenAiEndpoint;
use nanocode_model_wire::types::CacheRetention;
use nanocode_process_contracts::ShellExecutor;
use nanocode_tool_host::deadline::Deadline;
use nanocode_tool_host::runtime::ToolRuntime;
use nanocode_tool_host::{ToolExposure, Tools};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const DEFAULT_MODEL: &str = "gpt-6-astra";
const DIRECTORY: &str = "/tmp/freehand";

struct UnsupportedFactory;

impl AgentFactory for UnsupportedFactory {
    fn spawn(
        &self,
        _parent: AgentHandle,
        _options: SpawnOptions,
        _host_context: Option<Arc<str>>,
    ) -> BackendFuture<Result<(Agent, AgentEvents)>> {
        unsupported("spawn")
    }

    fn fork(
        &self,
        _parent: AgentHandle,
        _request: ForkRequest,
    ) -> BackendFuture<Result<(Agent, AgentEvents)>> {
        unsupported("fork")
    }
}

#[cfg(not(target_family = "wasm"))]
mod platform {
    use super::*;

    struct NativeSender(nanocode_http::Client);

    impl Sender for NativeSender {
        fn send(
            &self,
            req: nanocode_http::layer::Request,
        ) -> nanocode_http::layer::BoxFuture<
            '_,
            std::result::Result<nanocode_http::layer::Response, nanocode_http::layer::Error>,
        > {
            Box::pin(async move { nanocode_http::ClientSender::new(&self.0).send(req).await })
        }
    }

    pub fn native_sender() -> Result<Arc<dyn Sender>> {
        nanocode_tls::install_default_rustls_crypto_provider();
        let http = nanocode_http::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(30))
            .read_timeout(std::time::Duration::from_secs(600))
            .build()
            .map_err(|e| NanocodeError::InvalidRequest(e.to_string()))?;
        Ok(Arc::new(NativeSender(http)))
    }

    pub(super) fn env_endpoints() -> Endpoints {
        let var = |k| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        Endpoints {
            anthropic: var("ANTHROPIC_API_KEY").map(|key| AnthropicEndpoint {
                base_url: var("ANTHROPIC_BASE_URL")
                    .unwrap_or_else(|| AnthropicEndpoint::default().base_url),
                api_key: Some(key),
                subscription: false,
            }),
            openai: var("OPENAI_API_KEY").map(|key| OpenAiEndpoint {
                base_url: var("OPENAI_BASE_URL")
                    .unwrap_or_else(|| OpenAiEndpoint::default().base_url),
                api_key: Some(key),
                subscription: false,
                model_prefix: None,
            }),
            google: GoogleEndpoint::from_env(),
            ..Endpoints::default()
        }
    }

    pub(super) fn default_shell(services: &dyn HostServices) -> Result<Arc<dyn ShellExecutor>> {
        Ok(services.process_executors().shell(Vec::new()))
    }
}

#[cfg(target_family = "wasm")]
mod platform {
    use super::*;

    pub fn native_sender() -> Result<Arc<dyn Sender>> {
        Err(NanocodeError::InvalidRequest(
            "the freehand harness on wasm needs a host sender: FreehandHarness::sender".into(),
        ))
    }

    pub(super) fn env_endpoints() -> Endpoints {
        Endpoints::default()
    }

    pub(super) fn default_shell(_services: &dyn HostServices) -> Result<Arc<dyn ShellExecutor>> {
        Err(NanocodeError::InvalidRequest(
            "the freehand harness on wasm needs its tools from the host: freehand::host_tools"
                .into(),
        ))
    }
}

pub use platform::native_sender;

type Route = Arc<dyn Fn(&HarnessRequest) -> Result<Option<FreehandHarness>> + Send + Sync>;

#[must_use]
#[derive(Clone, Default)]
pub struct FreehandHarness {
    pub(crate) endpoints: Endpoints,
    route: Option<Route>,
    workspace: Option<Arc<Path>>,
    directory: Option<Arc<Path>>,
    tools: Option<Tools>,
    pub(crate) instructions: Option<String>,
    pub(crate) max_output_tokens: Option<u32>,
    pub(crate) context_window_tokens: Option<u64>,
    pub(crate) auto_compact_window_tokens: Option<u64>,
    pub(crate) headless: bool,
    pub(crate) cache_retention: Option<CacheRetention>,
    deadline: Option<Deadline>,
    pub(crate) spend: Option<Arc<dyn Spend>>,
    pub(crate) spend_cap: Option<UsdAmount>,
}

macro_rules! setters {
    ($($name:ident($ty:ty) => $($field:ident).+;)*) => {
        $(pub fn $name(mut self, value: $ty) -> Self { self.$($field).+ = Some(value); self })*
    };
}

macro_rules! const_setters {
    ($($name:ident($ty:ty) => $field:ident;)*) => {
        $(pub const fn $name(mut self, value: $ty) -> Self { self.$field = Some(value); self })*
    };
}

impl FreehandHarness {
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn selection(model: impl Into<String>) -> ModelSelection {
        ModelSelection::new(HarnessFamily::new(FAMILY), model)
    }

    setters! {
        anthropic(AnthropicEndpoint) => endpoints.anthropic;
        anthropic_sender(Arc<dyn Sender>) => endpoints.anthropic_sender;
        openai(OpenAiEndpoint) => endpoints.openai;
        google(GoogleEndpoint) => endpoints.google;
        google_sender(Arc<dyn Sender>) => endpoints.google_sender;
        sender(Arc<dyn Sender>) => endpoints.sender;
        tools(Tools) => tools;
        spend(Arc<dyn Spend>) => spend;
    }

    const_setters! {
        max_output_tokens(u32) => max_output_tokens;
        cache_retention(CacheRetention) => cache_retention;
        context_window_tokens(u64) => context_window_tokens;
        deadline(Deadline) => deadline;
        spend_cap(UsdAmount) => spend_cap;
    }

    pub const fn auto_compact_window_tokens(mut self, tokens: Option<u64>) -> Self {
        self.auto_compact_window_tokens = tokens;
        self
    }

    pub const fn headless(mut self, headless: bool) -> Self {
        self.headless = headless;
        self
    }

    pub fn route(
        mut self,
        route: impl Fn(&HarnessRequest) -> Result<Option<Self>> + Send + Sync + 'static,
    ) -> Self {
        self.route = Some(Arc::new(route));
        self
    }

    pub fn workspace(mut self, workspace: impl Into<PathBuf>) -> Self {
        self.workspace = Some(Arc::from(workspace.into()));
        self
    }

    pub fn directory(mut self, directory: impl Into<PathBuf>) -> Self {
        self.directory = Some(Arc::from(directory.into()));
        self
    }

    pub fn instructions(mut self, instructions: impl Into<String>) -> Self {
        let text = instructions.into();
        if !text.trim().is_empty() {
            self.instructions = Some(text);
        }
        self
    }

    async fn driver(mut self, request: RuntimeRequest) -> AgentResult {
        let RuntimeRequest {
            request: mut spec,
            settings,
            defaults,
            workspace,
            services,
            ..
        } = request;
        let settings = settings.or(&defaults);
        let model = spec.model.clone();
        let session_id = spec
            .durable_state
            .as_ref()
            .map(|s| s.state_id().to_owned())
            .or_else(|| spec.options.session_id.clone())
            .unwrap_or_else(|| format!("{FAMILY}-{}", nanocode_platform::uuid_v4()));
        let workspace = self.workspace.take().unwrap_or(workspace);
        let workspace = spec
            .spawn_factory
            .working_directory(&session_id)?
            .map_or(workspace, Arc::from);
        let eps = &mut self.endpoints;
        if eps.anthropic.is_none() && eps.openai.is_none() && eps.google.is_none() {
            let env = platform::env_endpoints();
            (eps.anthropic, eps.openai, eps.google) = (env.anthropic, env.openai, env.google);
        }
        if eps.sender.is_none() {
            eps.sender = native_sender().ok();
        }
        let wire = Wire::choose(model.as_str(), &self.endpoints)?;
        let (mut owner, mut journal, mut store, mut fact_log, mut initial) = (
            None,
            None,
            None,
            None,
            nanocode_durability::facts::Folded::<FreehandFold>::default(),
        );
        if let Some(state) = spec.durable_state.take() {
            (journal, store, fact_log) = (
                Some(state.child_journal()),
                Some(state.shared_store()),
                state.facts(),
            );
            if let Some(log) = &fact_log {
                initial = fold_facts::<FreehandFold>(log.as_ref())
                    .await
                    .map_err(|e| agent_error(e.into()))?;
            }
            if !state.facts_only() || fact_log.is_none() {
                let (acquired, cp) = state.acquire_agent().await.map_err(agent_error)?;
                owner = Some(Arc::new(acquired));
                if let Some(cp) = cp
                    && initial.state().template.is_none()
                {
                    *initial.state_mut() = cp
                        .decode::<FreehandCheckpoint>()
                        .map_err(agent_error)?
                        .state;
                }
            }
        }
        if let Some(cp) = spec.checkpoint.as_ref()
            && initial.state().template.is_none()
        {
            *initial.state_mut() = cp
                .payload()
                .decode::<FreehandCheckpoint>()
                .map_err(|e| NanocodeError::InvalidCheckpoint(e.to_string()))?
                .state;
        }
        let lineage = match (&spec.checkpoint, &spec.parent) {
            (Some(cp), _) => cp.lineage().clone(),
            (None, Some(p)) => Lineage::new(
                p.root_session_id(),
                Some(p.session_id().to_owned()),
                Origin::Subagent,
                1,
            ),
            (None, None) => Lineage::root(session_id.clone()),
        };
        let (backend_runtime, events) = BackendRuntime::new(session_id.clone());
        let handle = AgentHandle::new(
            session_id.clone(),
            model.clone(),
            Arc::new(UnsupportedFactory),
        )
        .with_root_session_id(lineage.root_session_id.clone())
        .with_origin(lineage.origin)
        .with_spawn_factory(spec.spawn_factory.clone())
        .with_child_journal(journal);
        let bad =
            |e: nanocode_tool_host::ToolsBuildError| NanocodeError::InvalidRequest(e.to_string());
        let selected = match self.tools.take() {
            Some(t) => t,
            None => match settings.tools.as_ref() {
                Some(t) => t.materialize(handle.clone()).map_err(bad)?,
                None => local_tools(
                    workspace.to_path_buf(),
                    platform::default_shell(services.as_ref())?,
                )
                .map_err(bad)?,
            },
        };
        let selected = services
            .prepare_tools(&handle, selected, store)
            .and_then(|t| t.into_builder().exposure(ToolExposure::DirectOnly).build())
            .map_err(bad)?
            .for_session(&handle.session_environment())
            .for_backend(handle.session_id(), FAMILY);
        let runtime = ToolRuntime::new_with_tools(workspace.to_path_buf(), Vec::new(), &selected);
        let wire = initial
            .state()
            .template
            .as_ref()
            .map_or(wire, |t| t.wire.clone());
        let thinking = initial.state().thinking.unwrap_or(spec.thinking);
        let safe: String = session_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let directory = self
            .directory
            .take()
            .as_deref()
            .unwrap_or_else(|| Path::new(DIRECTORY))
            .join(safe)
            .to_string_lossy()
            .into_owned();
        if self.instructions.is_none() {
            self.instructions = settings.instructions.as_deref().map(str::to_owned);
        }
        let deadline = self.deadline.take();
        let driver = Driver::new(
            self,
            session_id,
            lineage,
            workspace.to_path_buf(),
            directory,
            model,
            wire,
            runtime,
            handle,
            owner,
            thinking,
            deadline,
            fact_log,
            initial,
        );
        Ok((backend_runtime.bind(driver), events))
    }
}

impl BuiltinFormats for FreehandHarness {
    fn builtin_formats() -> Vec<Arc<dyn CheckpointFormat>> {
        vec![Arc::new(FreehandCheckpointFormat)]
    }

    fn gate_extracts() -> Vec<(BackendId, Arc<dyn nanocode_gates::Extract>)> {
        vec![(
            BackendId::new(FAMILY),
            Arc::new(FreehandExtract::new(
                HAND_TOOLS.iter().map(|n| (*n).to_owned()).collect(),
            )),
        )]
    }
}

impl RuntimeBackend for FreehandHarness {
    fn id(&self) -> BackendId {
        BackendId::new(FAMILY)
    }

    fn is_harness(&self) -> bool {
        true
    }

    fn default_model(&self) -> ModelSelection {
        Self::selection(DEFAULT_MODEL)
    }

    fn default_thinking(&self) -> Option<Thinking> {
        None
    }

    fn validate_model(&self, model: &str) -> Result<()> {
        if model.trim().is_empty() {
            return Err(NanocodeError::InvalidRequest(
                "a freehand model identifier must not be empty".into(),
            ));
        }
        Ok(())
    }

    fn checkpoint_format(&self) -> Option<Arc<dyn CheckpointFormat>> {
        Some(Arc::new(FreehandCheckpointFormat))
    }

    fn gate_extract(&self, tools: Vec<String>) -> Option<Arc<dyn nanocode_gates::Extract>> {
        Some(Arc::new(FreehandExtract::new(tools)))
    }

    fn build(&self, request: RuntimeRequest) -> BackendFuture<AgentResult> {
        let h = self.clone();
        Box::pin(async move {
            let routed = h
                .route
                .as_ref()
                .map(|r| r(&request.request))
                .transpose()?
                .flatten();
            routed.unwrap_or(h).driver(request).await
        })
    }
}
