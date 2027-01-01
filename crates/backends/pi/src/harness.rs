use crate::anthropic::AnthropicEndpoint;
#[cfg(not(target_family = "wasm"))]
use crate::anthropic::DEFAULT_ANTHROPIC_BASE_URL;
use crate::driver::{Driver, DriverConfig, decode_checkpoint_messages};
use crate::durability::{
    FAMILY, PiCheckpointFormat, PiCheckpointPayload, decode_messages, parse_thinking,
};
use crate::extract::PiExtract;
use crate::fold::PiFold;
use crate::google::GoogleEndpoint;
#[cfg(not(target_family = "wasm"))]
use crate::openai::DEFAULT_OPENAI_BASE_URL;
use crate::openai::OpenAiEndpoint;
use crate::prompts::ContextFile;
use crate::sim::{Mutation, mutated};
use crate::tools::{HAND_TOOLS, local_tools};
use crate::types::{CacheRetention, PiMessage};
use nanocode_agent_config::configuration::{
    AgentResult, BuiltinFormats, HostServices, RuntimeBackend, RuntimeRequest,
};
use nanocode_agent_core::{
    Agent, AgentHandle, BackendId, ForkRequest, HarnessFamily, Lineage, ModelSelection,
    NanocodeError, Origin, Result, SpawnOptions, Thinking,
    backend::{AgentFactory, BackendFuture, BackendRuntime},
    events::AgentEvents,
};
use nanocode_durability::{
    CheckpointFormat, DurableOwner, DurableSession, agent_error,
    facts::{FactLog, Folded, fold_facts},
};
use nanocode_http::layer::Sender;
use nanocode_process_contracts::ShellExecutor;
use nanocode_tool_host::deadline::Deadline;
use nanocode_tool_host::runtime::ToolRuntime;
use nanocode_tool_host::{ToolExposure, Tools};
use std::path::PathBuf;
use std::sync::Arc;

pub const DEFAULT_MODEL: &str = "claude-opus-5-5";

fn inv(e: impl ToString) -> NanocodeError {
    NanocodeError::InvalidRequest(e.to_string())
}

struct UnsupportedFactory;

impl AgentFactory for UnsupportedFactory {
    fn spawn(
        &self,
        _: AgentHandle,
        _: SpawnOptions,
        _: Option<Arc<str>>,
    ) -> BackendFuture<Result<(Agent, AgentEvents)>> {
        Box::pin(async {
            Err(NanocodeError::UnsupportedCapability {
                capability: "spawn",
            })
        })
    }

    fn fork(&self, _: AgentHandle, _: ForkRequest) -> BackendFuture<Result<(Agent, AgentEvents)>> {
        Box::pin(async { Err(NanocodeError::UnsupportedCapability { capability: "fork" }) })
    }
}

#[cfg(not(target_family = "wasm"))]
struct NativeSender(nanocode_http::Client);

#[cfg(not(target_family = "wasm"))]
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

#[cfg(not(target_family = "wasm"))]
fn env_str(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

pub fn native_sender() -> Result<Arc<dyn Sender>> {
    #[cfg(not(target_family = "wasm"))]
    {
        nanocode_tls::install_default_rustls_crypto_provider();
        let http = nanocode_http::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(30))
            .read_timeout(std::time::Duration::from_secs(600))
            .build()
            .map_err(inv)?;
        Ok(Arc::new(NativeSender(http)))
    }
    #[cfg(target_family = "wasm")]
    Err(NanocodeError::InvalidRequest(
        "the pi harness on wasm needs a host sender: PiHarness::sender".into(),
    ))
}

fn default_endpoints() -> (
    Option<AnthropicEndpoint>,
    Option<OpenAiEndpoint>,
    Option<GoogleEndpoint>,
) {
    #[cfg(not(target_family = "wasm"))]
    {
        let a = env_str("ANTHROPIC_API_KEY").map(|key| AnthropicEndpoint {
            base_url: env_str("ANTHROPIC_BASE_URL")
                .unwrap_or_else(|| DEFAULT_ANTHROPIC_BASE_URL.to_owned()),
            api_key: Some(key),
            subscription: false,
        });
        let o = env_str("OPENAI_API_KEY").map(|key| OpenAiEndpoint {
            base_url: env_str("OPENAI_BASE_URL")
                .unwrap_or_else(|| DEFAULT_OPENAI_BASE_URL.to_owned()),
            api_key: Some(key),
            subscription: false,
            model_prefix: None,
        });
        (a, o, GoogleEndpoint::from_env())
    }
    #[cfg(target_family = "wasm")]
    (None, None, None)
}

fn default_shell(services: &dyn HostServices) -> Result<Arc<dyn ShellExecutor>> {
    #[cfg(not(target_family = "wasm"))]
    {
        Ok(services.process_executors().shell(Vec::new()))
    }
    #[cfg(target_family = "wasm")]
    {
        let _ = services;
        Err(NanocodeError::InvalidRequest(
            "the pi harness on wasm needs its tools from the host: pi::host_tools".into(),
        ))
    }
}

#[derive(Default)]
struct LoadedDurable {
    owner: Option<Arc<DurableOwner>>,
    journal: Option<nanocode_agent_core::backend::ChildJournal>,
    store: Option<nanocode_durability::SharedStore>,
    facts: Option<Arc<dyn FactLog>>,
    fold: Option<Folded<PiFold>>,
    messages: Vec<PiMessage>,
    payload: Option<PiCheckpointPayload>,
}

async fn load_durable(state: Option<DurableSession>) -> Result<LoadedDurable> {
    let Some(state) = state else {
        return Ok(LoadedDurable::default());
    };
    let mut out = LoadedDurable {
        journal: Some(state.child_journal()),
        store: Some(state.shared_store()),
        facts: state.facts(),
        ..Default::default()
    };
    if let Some(log) = &out.facts {
        out.fold = Some(
            fold_facts::<PiFold>(log.as_ref())
                .await
                .map_err(|e| agent_error(e.into()))?,
        );
    }
    let fold_msgs = out
        .fold
        .as_ref()
        .map(|f| f.state().messages.clone())
        .unwrap_or_default();
    if state.facts_only() && out.facts.is_some() {
        out.messages = fold_msgs;
        return Ok(out);
    }
    let (owner, cp) = state.acquire_agent().await.map_err(agent_error)?;
    let decoded = cp
        .as_ref()
        .and_then(|e| e.decode::<serde_json::Value>().ok());
    out.payload = decoded
        .as_ref()
        .and_then(|v| serde_json::from_value::<PiCheckpointPayload>(v.clone()).ok());
    out.messages = if !fold_msgs.is_empty() {
        fold_msgs
    } else {
        decoded.as_ref().map(decode_messages).unwrap_or_default()
    };
    out.owner = Some(Arc::new(owner));
    Ok(out)
}

#[derive(Clone, Default)]
pub struct PiHarness {
    anthropic: Option<AnthropicEndpoint>,
    anthropic_sender: Option<Arc<dyn Sender>>,
    openai: Option<OpenAiEndpoint>,
    google: Option<GoogleEndpoint>,
    google_sender: Option<Arc<dyn Sender>>,
    sender: Option<Arc<dyn Sender>>,
    workspace: Option<Arc<std::path::Path>>,
    tools: Option<Tools>,
    instructions: Option<String>,
    context_files: Vec<ContextFile>,
    max_output_tokens: Option<u32>,
    context_window_tokens: Option<u64>,
    auto_compact_window_tokens: Option<u64>,
    headless: bool,
    cache_retention: Option<CacheRetention>,
    deadline: Option<Deadline>,
}

impl PiHarness {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn selection(model: impl Into<String>) -> ModelSelection {
        ModelSelection::new(HarnessFamily::new(FAMILY), model)
    }

    pub fn anthropic(mut self, endpoint: AnthropicEndpoint) -> Self {
        self.anthropic = Some(endpoint);
        self
    }

    pub fn anthropic_sender(mut self, sender: Arc<dyn Sender>) -> Self {
        self.anthropic_sender = Some(sender);
        self
    }

    pub fn openai(mut self, endpoint: OpenAiEndpoint) -> Self {
        self.openai = Some(endpoint);
        self
    }

    pub fn google(mut self, endpoint: GoogleEndpoint) -> Self {
        self.google = Some(endpoint);
        self
    }

    pub fn google_sender(mut self, sender: Arc<dyn Sender>) -> Self {
        self.google_sender = Some(sender);
        self
    }

    pub fn context_files(mut self, files: Vec<ContextFile>) -> Self {
        self.context_files = files;
        self
    }

    pub fn sender(mut self, sender: Arc<dyn Sender>) -> Self {
        self.sender = Some(sender);
        self
    }

    pub fn workspace(mut self, workspace: impl Into<PathBuf>) -> Self {
        self.workspace = Some(Arc::from(workspace.into()));
        self
    }

    pub fn tools(mut self, tools: Tools) -> Self {
        self.tools = Some(tools);
        self
    }

    pub fn instructions(mut self, instructions: impl Into<String>) -> Self {
        let text = instructions.into();
        if !text.trim().is_empty() {
            self.instructions = Some(text);
        }
        self
    }

    pub const fn max_output_tokens(mut self, tokens: u32) -> Self {
        self.max_output_tokens = Some(tokens);
        self
    }

    pub const fn cache_retention(mut self, retention: CacheRetention) -> Self {
        self.cache_retention = Some(retention);
        self
    }

    pub const fn context_window_tokens(mut self, tokens: u64) -> Self {
        self.context_window_tokens = Some(tokens);
        self
    }

    pub const fn auto_compact_window_tokens(mut self, tokens: Option<u64>) -> Self {
        self.auto_compact_window_tokens = tokens;
        self
    }

    pub const fn headless(mut self, headless: bool) -> Self {
        self.headless = headless;
        self
    }

    pub const fn deadline(mut self, deadline: Deadline) -> Self {
        self.deadline = Some(deadline);
        self
    }
}

impl BuiltinFormats for PiHarness {
    fn builtin_formats() -> Vec<Arc<dyn CheckpointFormat>> {
        vec![Arc::new(PiCheckpointFormat)]
    }

    fn gate_extracts() -> Vec<(BackendId, Arc<dyn nanocode_gates::Extract>)> {
        let tools = HAND_TOOLS.iter().map(|&n| n.to_owned()).collect();
        vec![(BackendId::new(FAMILY), Arc::new(PiExtract::new(tools)))]
    }
}

impl RuntimeBackend for PiHarness {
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
                "Pi model identifier must not be empty".into(),
            ));
        }
        Ok(())
    }

    fn checkpoint_format(&self) -> Option<Arc<dyn CheckpointFormat>> {
        Some(Arc::new(PiCheckpointFormat))
    }

    fn gate_extract(&self, tools: Vec<String>) -> Option<Arc<dyn nanocode_gates::Extract>> {
        Some(Arc::new(PiExtract::new(tools)))
    }

    fn build(&self, request: RuntimeRequest) -> BackendFuture<AgentResult> {
        let h = self.clone();
        Box::pin(async move {
            let RuntimeRequest {
                request: mut spec,
                settings,
                defaults,
                workspace,
                services,
                ..
            } = request;
            let workspace = h.workspace.clone().unwrap_or(workspace);
            let settings = settings.or(&defaults);
            let model = spec.model.clone();
            let sid = spec
                .durable_state
                .as_ref()
                .map(|s| s.state_id().to_owned())
                .or_else(|| spec.options.session_id.clone())
                .unwrap_or_else(|| format!("pi-{}", nanocode_platform::uuid_v4()));
            let workspace = spec
                .spawn_factory
                .working_directory(&sid)?
                .map_or(workspace, Arc::from);
            let loaded = load_durable(spec.durable_state.take()).await?;
            let cp_payload = loaded.payload.or_else(|| {
                spec.checkpoint
                    .as_ref()
                    .and_then(|c| c.payload().decode().ok())
            });
            let initial_messages = if !loaded.messages.is_empty() {
                loaded.messages
            } else {
                spec.checkpoint
                    .as_ref()
                    .map(decode_checkpoint_messages)
                    .unwrap_or_default()
            };
            let lineage = spec
                .checkpoint
                .as_ref()
                .map(|c| c.lineage().clone())
                .or_else(|| {
                    spec.parent.as_ref().map(|p| {
                        Lineage::new(
                            p.root_session_id(),
                            Some(p.session_id().to_owned()),
                            Origin::Subagent,
                            1,
                        )
                    })
                })
                .unwrap_or_else(|| Lineage::root(sid.clone()));

            let (backend_runtime, events) = BackendRuntime::new(sid.clone());
            let handle = AgentHandle::new(sid.clone(), model.clone(), Arc::new(UnsupportedFactory))
                .with_root_session_id(lineage.root_session_id.clone())
                .with_origin(lineage.origin)
                .with_spawn_factory(spec.spawn_factory.clone())
                .with_child_journal(loaded.journal);

            let tools = if let Some(t) = h.tools.clone() {
                t
            } else if let Some(t) = settings.tools.as_ref() {
                t.materialize(handle.clone()).map_err(inv)?
            } else {
                local_tools(workspace.to_path_buf(), default_shell(services.as_ref())?)
                    .map_err(inv)?
            };
            let builder = services
                .prepare_tools(&handle, tools, loaded.store)
                .map_err(inv)?
                .into_builder()
                .exposure(ToolExposure::DirectOnly);
            #[cfg(not(target_family = "wasm"))]
            let builder = if mutated(Mutation::ConfiguredProvidersMissing) {
                builder
            } else {
                settings
                    .providers
                    .iter()
                    .fold(builder, |b, p| b.shared_provider(Arc::clone(p)))
            };
            let tools = builder
                .build()
                .map_err(inv)?
                .for_session(&handle.session_environment())
                .for_backend(handle.session_id(), FAMILY);
            let runtime = ToolRuntime::new_with_tools(workspace.to_path_buf(), Vec::new(), &tools);

            let (def_a, def_o, def_g) = default_endpoints();
            let sender = h.sender.clone().or_else(|| native_sender().ok());
            let fs = loaded.fold.as_ref().map(Folded::state);
            let cp = cp_payload.as_ref();
            let thinking = (!mutated(Mutation::ResumeDropsThinking))
                .then(|| {
                    fs.and_then(|s| s.thinking)
                        .or_else(|| cp.and_then(|p| parse_thinking(&p.thinking)))
                })
                .flatten()
                .unwrap_or(spec.thinking);
            let initial_template = (!mutated(Mutation::ResumeRebuildsPrefix))
                .then(|| {
                    fs.and_then(|s| s.template.clone())
                        .or_else(|| cp.and_then(|p| p.template.clone()))
                })
                .flatten();
            let (restored_ret, initial_last_request_unix_ms) =
                if mutated(Mutation::ResumeDropsOneHourCache) {
                    (None, 0)
                } else if let Some(s) = fs {
                    (s.resolved_cache_retention(), s.last_request_unix_ms)
                } else if let Some(p) = cp {
                    (p.resolved_cache_retention(), p.last_request_unix_ms)
                } else {
                    (None, 0)
                };
            let is_sub = lineage.depth > 0 && lineage.origin == Origin::Subagent;
            let cache_retention = if is_sub {
                if mutated(Mutation::SubagentPromotesOneHourCache) {
                    CacheRetention::Long
                } else {
                    restored_ret.unwrap_or(CacheRetention::Short)
                }
            } else {
                h.cache_retention
                    .or(restored_ret)
                    .unwrap_or(CacheRetention::Short)
            };
            let (initial_last_input_tokens, initial_last_est_tokens) = match (fs, cp) {
                (Some(s), _) => (s.last_input_tokens, s.last_est_tokens),
                (None, Some(p)) => (p.last_input_tokens, p.last_est_tokens),
                (None, None) => (0, 0),
            };

            let driver = Driver::new(DriverConfig {
                session_id: sid,
                lineage,
                workspace: workspace.to_path_buf(),
                model,
                thinking,
                max_output_tokens: h.max_output_tokens,
                context_window: h.context_window_tokens,
                auto_compact_window: h.auto_compact_window_tokens,
                headless: h.headless,
                deadline: h.deadline,
                append_system_prompt: h
                    .instructions
                    .clone()
                    .or_else(|| settings.instructions.as_deref().map(str::to_owned)),
                context_files: h.context_files.clone(),
                anthropic: h.anthropic.clone().or(def_a),
                anthropic_sender: h.anthropic_sender.clone().or_else(|| sender.clone()),
                openai: h.openai.clone().or(def_o),
                google: h.google.clone().or(def_g),
                google_sender: h.google_sender.clone().or_else(|| sender.clone()),
                sender,
                runtime,
                handle,
                durable: loaded.owner,
                fact_log: loaded.facts,
                initial_fold: loaded.fold,
                initial_messages,
                initial_template,
                cache_retention,
                initial_last_request_unix_ms,
                initial_last_input_tokens,
                initial_last_est_tokens,
            });
            Ok((backend_runtime.bind(driver), events))
        })
    }
}
