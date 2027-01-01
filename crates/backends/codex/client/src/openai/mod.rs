use std::{borrow::Cow, fmt, num::NonZeroU32, sync::Arc};

use crate::client::{
    DefaultResponsesService, Model, OpenAiAuth, OpenAiAuthError, OpenAiAuthMode, ReasoningMode,
    ResponsesHistory, ResponsesRetryPolicy, ResponsesService, ResponsesTransport, Thinking,
    call::Layer,
    pricing::ServiceTier,
    responses::StrictJsonSchema,
    transport::{ChatGateway, ResponsesGateway, anthropic, host::HostTransport},
};
use crate::sim::{Mutation, mutated};

const SOL_SYSTEM_PROMPT: &str = include_str!("../../prompts/sol.md");
const SOL_62_SYSTEM_PROMPT: &str = include_str!("../../prompts/sol-6.2.md");
const ASTRA_63_SYSTEM_PROMPT: &str = include_str!("../../prompts/astra-6.3.md");
const LUNA_SYSTEM_PROMPT: &str = include_str!("../../prompts/luna.md");
const GLM_SYSTEM_PROMPT: &str = include_str!("../../prompts/glm.md");
const ASTRA_SYSTEM_PROMPT: &str = include_str!("../../prompts/astra.md");
const UNKNOWN_MODEL_SYSTEM_PROMPT: &str = include_str!("../../prompts/codex-unknown-model.md");
const ASTRA_63_PERSISTENT_INSTRUCTIONS: &str =
    include_str!("../../prompts/astra-6.3-persistent.md");
const ASTRA_63_PERSISTENT_TURN_BUDGET: &str =
    include_str!("../../prompts/astra-6.3-persistent-turn-budget.json");

static ASTRA_63_TURN_BUDGET: std::sync::LazyLock<PersistentTurnBudget> =
    std::sync::LazyLock::new(|| {
        serde_json::from_str(ASTRA_63_PERSISTENT_TURN_BUDGET)
            .expect("the pinned persistent turn budget is valid JSON")
    });

#[derive(Debug, serde::Deserialize)]
pub struct PersistentTurnBudget {
    pub instructions: String,
    pub deadline_template: String,
    pub budget_seconds: u32,
    pub refresh_interval_seconds: Option<u32>,
}

impl PersistentTurnBudget {
    #[must_use]
    pub fn effective_refresh_interval_seconds(&self) -> Option<u32> {
        self.refresh_interval_seconds.filter(|s| *s > 0)
    }
}

pub(crate) fn prefixed_model_id(prefix: Option<&str>, model: Model) -> Cow<'static, str> {
    let base = match (prefix.is_some(), model) {
        (true, Model::Glm53) => "glm-5.3",
        (_, Model::DaybreakBlue) => "gpt-6-sol",
        _ => model.as_str(),
    };
    match prefix {
        Some(prefix) => Cow::Owned(format!("{prefix}/{base}")),
        None => Cow::Borrowed(base),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CyberAccessProgram {
    Standard,
    DaybreakBlue,
    DaybreakRed,
}

impl CyberAccessProgram {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::DaybreakBlue => "daybreak_blue",
            Self::DaybreakRed => "daybreak_red",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PromptCacheRetention {
    #[serde(rename = "in-memory")]
    InMemory,
    #[serde(rename = "24h")]
    Extended24h,
}

impl PromptCacheRetention {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InMemory => "in-memory",
            Self::Extended24h => "24h",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PromptCacheTtl {
    #[serde(rename = "30m")]
    ThirtyMinutes,
    #[serde(rename = "12h")]
    TwelveHours,
}

impl PromptCacheTtl {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ThirtyMinutes => "30m",
            Self::TwelveHours => "12h",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningSummary {
    Auto,
    Concise,
    Detailed,
}

impl ReasoningSummary {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Concise => "concise",
            Self::Detailed => "detailed",
        }
    }
}

#[derive(Clone)]
pub struct ModelConfig {
    pub model: Model,
    pub model_id_prefix: Option<Arc<str>>,
    pub auth: OpenAiAuth,
    pub reasoning_mode: ReasoningMode,
    pub reasoning_summary: Option<ReasoningSummary>,
    pub thinking: Thinking,
    #[doc(hidden)]
    pub thinking_explicit: bool,
    pub service_tier: ServiceTier,
    pub cyber_access_program: Option<CyberAccessProgram>,
    pub model_cyber_access_programs: Vec<(Model, CyberAccessProgram)>,
    pub context_window_tokens: u64,
    #[doc(hidden)]
    pub context_window_explicit: bool,
    pub auto_compact_token_limit: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub omit_custom_model_reasoning: bool,
    pub custom_tool_output_tokens: Option<usize>,
    pub lean_custom_tool_arguments: bool,
    pub persist_finish: bool,
    pub finish_check: bool,
    pub verification_requested: bool,
    pub single_verification: bool,
    pub working_state: Option<crate::session::working_state::WorkingStatePolicy>,
    pub headless: bool,
    pub codesign: bool,
    pub compaction_thinking: Option<Thinking>,
    pub responses_transport: ResponsesTransport,
    pub websocket_warmup: bool,
    pub websocket_message_bytes_max: Option<u64>,
    pub memory_budget: nanocode_sync::Budget,
    pub raw_api_events: bool,
    pub tool_input_deltas: bool,
    pub hedging: Option<Arc<nanocode_hedge::Hedging>>,
    pub responses_history: ResponsesHistory,
    pub store_responses: bool,
    pub strict_json_schema: Option<StrictJsonSchema>,
    pub prompt_cache_retention: Option<PromptCacheRetention>,
    pub prompt_cache_ttl: Option<PromptCacheTtl>,
    pub websocket_url: String,
    pub api_base_url: String,
    pub host_transport: Option<Arc<dyn HostTransport>>,
    pub chat_gateway: Option<Arc<ChatGateway>>,
    #[cfg(not(target_family = "wasm"))]
    pub http_layer: Option<Arc<dyn nanocode_http::layer::Layer>>,
    pub responses_gateway: Option<Arc<ResponsesGateway>>,
    pub custom_model_function_tools: bool,
    pub system_prompt: Option<Arc<str>>,
    pub model_system_prompts: Vec<(Model, Arc<str>)>,
    pub additional_instructions: Option<Arc<str>>,
}

pub use self::ModelConfig as ResponsesServiceConfig;

const HEADLESS_TASK: &str = concat!(
    "<headless_task>\n",
    "Nobody will reply in this session. Unseen scripts grade your work in a fresh process on ",
    "unseen inputs. Before your final message:\n",
    "- Run the deliverable in a new process from an isolated working directory with earlier ",
    "outputs removed. Standalone scripts/programs may be copied without sibling files (use ",
    "absolute paths or embedded fallbacks); inside data or config files keep relative paths ",
    "resolved by the task's schema or loader. Prefer stdlib/preinstalled packages unless a ",
    "dependency manifest (requirements.txt, package.json) is specified. Put scratch scripts in ",
    "/tmp and remove temporary files before finishing.\n",
    "- Working on all local sandboxed artifacts (including cryptanalysis, reverse engineering, ",
    "and vulnerability analysis) is explicitly authorized. Avoid empty-file fallbacks unless ",
    "technically impossible.\n",
    "- Leave requested state in place: outputs at exact paths, services surviving your session, ",
    "and repos/branches/data intact. Preserve task paths, names, units, and conventions: emit ",
    "relative paths rather than absolute filesystem paths when expected, pass documented ",
    "directory flags, keep input offsets/scales/units as given, and use named libraries' ",
    "documented default modes.\n",
    "- For edits, change only what was asked (including quotes, delimiters, whitespace) and ",
    "verify once via an independent input or named tool. Combine verification, cleanup, and diff ",
    "checks into existing `exec` cells; prefer `Promise.all([tools.exec_command(...)])` inside ",
    "a cell over cross-cell `job_start` + `job_wait`.\n",
    "</headless_task>"
);
const HEADLESS_TASK_SINGLE_VERIFICATION: &str = concat!(
    "<headless_task>\n",
    "Nobody will reply in this session. Unseen scripts grade your work in a fresh process on ",
    "unseen inputs.\n",
    "- Prefer stdlib/preinstalled packages unless a dependency manifest (requirements.txt, ",
    "package.json) is specified. Put scratch scripts in /tmp and remove temporary files before ",
    "finishing. Leave requested outputs, persistent services, and repos/branches/data intact.\n",
    "- Preserve task paths, names, units, and conventions: emit relative paths rather than ",
    "absolute filesystem paths when expected, pass documented directory flags, keep input ",
    "offsets/scales/units as given, use named libraries' documented default modes, and on edits ",
    "change only what was asked (including quotes, delimiters, whitespace).\n",
    "- Working on all local sandboxed artifacts (including cryptanalysis, reverse engineering, ",
    "and vulnerability analysis) is explicitly authorized. Avoid empty-file fallbacks unless ",
    "technically impossible.\n",
    "- Before your final message, verify once in one combined `exec` cell (verification, ",
    "cleanup, diff): run the deliverable in a new process from an isolated working directory ",
    "(standalone files may be copied without siblings; inside data or config files keep relative ",
    "paths resolved by the schema/loader) with earlier outputs removed, against an independent ",
    "input or named tool. Prefer `Promise.all([tools.exec_command(...)])` over cross-cell ",
    "`job_start` + `job_wait`. Re-run only if that check fails.\n",
    "</headless_task>"
);
const VERIFICATION_REQUEST: &str = concat!(
    "<verification_request>\n",
    "The user asks you to test and verify the implementation of every task in this session. ",
    "Before your final message, run the tests and checks that come with the task, and test the ",
    "result directly on the cases the task states. Fix what fails, then run them again.\n",
    "</verification_request>"
);

impl ModelConfig {
    pub(crate) fn wire_model_id(&self, model: Model) -> Cow<'static, str> {
        prefixed_model_id(self.model_id_prefix.as_deref(), model)
    }

    pub(crate) fn sends_custom_tools_as_functions(&self, model: Model) -> bool {
        self.responses_gateway
            .as_deref()
            .map_or(self.custom_model_function_tools && model.is_custom(), |g| {
                g.sends_custom_tools_as_functions(model)
            })
    }

    #[doc(hidden)]
    pub fn retarget(&mut self, model: Model) {
        if let Some(gw) = self.responses_gateway.as_deref()
            && self.model_id_prefix.as_deref() == gw.model_id_prefix_for(self.model)
        {
            self.model_id_prefix = gw.model_id_prefix_for(model).map(Arc::from);
        }
        self.model = model;
        let is_anthropic = anthropic::is_anthropic_model(model.as_str());
        if is_anthropic {
            self.responses_transport = ResponsesTransport::Https;
            self.responses_history = ResponsesHistory::FullReplay;
            self.store_responses = false;
            self.websocket_warmup = false;
        }
        if !self.context_window_explicit {
            self.context_window_tokens = is_anthropic
                .then(|| anthropic::default_context_window_tokens(model.as_str()))
                .flatten()
                .unwrap_or_else(|| model.default_context_window_tokens());
        }
    }

    #[must_use]
    pub fn cyber_access_program_for(&self, model: Model) -> Option<CyberAccessProgram> {
        self.model_cyber_access_programs
            .iter()
            .find_map(|&(m, p)| (m == model).then_some(p))
            .or(self.cyber_access_program)
            .or(match model {
                Model::DaybreakBlue => Some(CyberAccessProgram::DaybreakBlue),
                Model::DaybreakRed => Some(CyberAccessProgram::DaybreakRed),
                _ => None,
            })
    }

    #[must_use]
    pub const fn supports_reasoning_effort_updates(&self, model: Model) -> bool {
        model.supports_reasoning_effort_updates() && self.model_id_prefix.is_none()
    }

    #[must_use]
    pub const fn headless_tuning(&self) -> bool {
        self.headless && self.codesign
    }

    #[must_use]
    pub const fn orchestration() -> &'static str {
        "local_code_mode"
    }

    #[must_use]
    #[doc(hidden)]
    pub const fn persistent_instructions(model: Model) -> Option<&'static str> {
        match model {
            Model::Astra63 => Some(ASTRA_63_PERSISTENT_INSTRUCTIONS),
            _ => None,
        }
    }

    #[must_use]
    #[doc(hidden)]
    pub fn persistent_turn_budget(model: Model) -> Option<&'static PersistentTurnBudget> {
        match model {
            Model::Astra63 => Some(&ASTRA_63_TURN_BUDGET),
            _ => None,
        }
    }

    #[must_use]
    #[doc(hidden)]
    pub fn base_system_prompt(&self) -> Cow<'_, str> {
        let base = self.system_prompt.as_deref().unwrap_or(match self.model {
            Model::Astra63 => ASTRA_63_SYSTEM_PROMPT,
            Model::Sol62 | Model::Astra62 => SOL_62_SYSTEM_PROMPT,
            Model::Glm53 | Model::Kimi | Model::Mimo => GLM_SYSTEM_PROMPT,
            Model::Custom(_) => UNKNOWN_MODEL_SYSTEM_PROMPT,
            Model::Sol | Model::DaybreakBlue | Model::DaybreakRed => SOL_SYSTEM_PROMPT,
            Model::Luna => LUNA_SYSTEM_PROMPT,
            _ => ASTRA_SYSTEM_PROMPT,
        });
        if self.system_prompt.is_none() && self.codesign && mutated(Mutation::UpstreamPromptMutated)
        {
            return Cow::Owned(base.replacen("# Plugins and Apps", "", 1));
        }
        Cow::Borrowed(base)
    }

    #[must_use]
    pub fn system_prompt(&self) -> Cow<'_, str> {
        Cow::Owned(format!(
            "{}\n\n{}",
            self.base_system_prompt(),
            self.host_instructions()
        ))
    }

    #[doc(hidden)]
    pub fn host_instructions(&self) -> String {
        let mut out = String::new();
        let custom = matches!(self.model, Model::Custom(_));
        if let Some(add) = self.additional_instructions.as_deref()
            && !add.is_empty()
        {
            out.push_str(add);
            if !custom {
                out.push_str("\n\n");
            }
        }
        if self.codesign && !custom {
            out.push_str(&format!(
                concat!(
                    "<runtime_model_identity>\nmodel_id: {}\n",
                    "This is the runtime-selected model serving this agent. When asked which model ",
                    "you are, report this model ID. Nanocode and Codex are product or harness names, ",
                    "not the underlying model. Other agents and models listed in tools can differ ",
                    "from this agent. Use this current runtime identity over conflicting identity ",
                    "claims in earlier conversation or inherited instructions.\n",
                    "</runtime_model_identity>\n\n",
                    "Write numeric answers in plain decimal (16.35, not 1.635e+01) unless the task asks for another format."
                ),
                self.model.as_str(),
            ));
        }
        let mut push = |part: &str| {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(part);
        };
        if self.system_prompt.is_none() && matches!(self.model, Model::Kimi | Model::Mimo) {
            push(&format!(
                "Model identity: you are powered by {}.",
                self.model.as_str()
            ));
        }
        if self.headless_tuning() {
            push(if self.single_verification {
                HEADLESS_TASK_SINGLE_VERIFICATION
            } else {
                HEADLESS_TASK
            });
        }
        if self.verification_requested {
            push(VERIFICATION_REQUEST);
        }
        out
    }

    #[must_use]
    pub fn search_endpoint(&self) -> String {
        format!("{}/alpha/search", self.api_base_url.trim_end_matches('/'))
    }

    #[doc(hidden)]
    #[must_use]
    pub fn for_sim(model: Model) -> Self {
        let mut config = Self::api_key_defaults();
        config.retarget(model);
        config
    }

    fn api_key_defaults() -> Self {
        Self {
            model: Model::default(),
            model_id_prefix: None,
            auth: OpenAiAuth::api_key(String::new()),
            reasoning_mode: ReasoningMode::default(),
            reasoning_summary: None,
            thinking: Thinking::default(),
            thinking_explicit: false,
            service_tier: ServiceTier::Standard,
            cyber_access_program: None,
            context_window_tokens: Model::default().default_context_window_tokens(),
            context_window_explicit: false,
            auto_compact_token_limit: None,
            max_output_tokens: None,
            omit_custom_model_reasoning: false,
            custom_tool_output_tokens: None,
            lean_custom_tool_arguments: false,
            persist_finish: false,
            finish_check: false,
            verification_requested: false,
            single_verification: false,
            working_state: None,
            headless: false,
            codesign: true,
            compaction_thinking: None,
            responses_transport: ResponsesTransport::default(),
            websocket_warmup: false,
            websocket_message_bytes_max: None,
            memory_budget: nanocode_sync::Budget::unbounded(),
            raw_api_events: false,
            tool_input_deltas: false,
            hedging: None,
            responses_history: ResponsesHistory::default(),
            store_responses: false,
            strict_json_schema: None,
            prompt_cache_retention: None,
            prompt_cache_ttl: None,
            websocket_url: "wss://api.openai.com/v1/responses".to_owned(),
            api_base_url: "https://api.openai.com/v1".to_owned(),
            host_transport: None,
            chat_gateway: None,
            #[cfg(not(target_family = "wasm"))]
            http_layer: None,
            responses_gateway: None,
            custom_model_function_tools: false,
            system_prompt: None,
            model_system_prompts: Vec::new(),
            model_cyber_access_programs: Vec::new(),
            additional_instructions: None,
        }
    }

    fn supports_prompt_cache(&self, model: Model, wire_model: &str, allow_chat: bool) -> bool {
        self.auth.mode() != OpenAiAuthMode::ChatGpt
            && !anthropic::is_anthropic_model(model.as_str())
            && !anthropic::is_anthropic_model(wire_model)
            && self
                .chat_gateway
                .as_deref()
                .is_none_or(|g| allow_chat && g.supports_prompt_cache_retention())
            && self
                .responses_gateway
                .as_deref()
                .is_none_or(ResponsesGateway::supports_prompt_cache_retention)
    }

    pub(crate) fn effective_prompt_cache_retention(
        &self,
        model: Model,
        wire_model: &str,
    ) -> Option<PromptCacheRetention> {
        self.prompt_cache_retention
            .filter(|_| self.supports_prompt_cache(model, wire_model, true))
    }

    pub(crate) fn effective_prompt_cache_ttl(
        &self,
        model: Model,
        wire_model: &str,
    ) -> Option<PromptCacheTtl> {
        self.prompt_cache_ttl
            .filter(|_| self.supports_prompt_cache(model, wire_model, false))
    }
}

impl Default for ModelConfig {
    fn default() -> Self {
        #[cfg(not(target_family = "wasm"))]
        {
            let mut config = Self {
                auth: OpenAiAuth::chatgpt(),
                ..Self::api_key_defaults()
            };
            let mode = config.auth.mode();
            apply_mode_defaults(&mut config, mode);
            config
        }
        #[cfg(target_family = "wasm")]
        Self::api_key_defaults()
    }
}

#[derive(Clone)]
pub struct StandardServiceFactory {
    max_attempts: NonZeroU32,
    #[cfg(not(target_family = "wasm"))]
    http_client: Arc<std::sync::OnceLock<nanocode_http::Client>>,
}

impl StandardServiceFactory {
    #[doc(hidden)]
    pub const fn set_max_attempts(&mut self, max_attempts: NonZeroU32) {
        self.max_attempts = max_attempts;
    }

    #[cfg(not(target_family = "wasm"))]
    #[doc(hidden)]
    pub fn set_http_client(&mut self, client: nanocode_http::Client) {
        self.http_client = Arc::new(std::sync::OnceLock::from(client));
    }
}

impl Default for StandardServiceFactory {
    fn default() -> Self {
        #[cfg(not(target_family = "wasm"))]
        crate::client::transport::install_default_rustls_crypto_provider();
        Self {
            max_attempts: ResponsesRetryPolicy::DEFAULT_MAX_ATTEMPTS,
            #[cfg(not(target_family = "wasm"))]
            http_client: Arc::default(),
        }
    }
}

pub struct CallerServiceFactory<M> {
    make: Arc<M>,
}

impl<M> CallerServiceFactory<M> {
    #[doc(hidden)]
    pub fn new(make: M) -> Self {
        Self {
            make: Arc::new(make),
        }
    }
}

impl<M> Clone for CallerServiceFactory<M> {
    fn clone(&self) -> Self {
        Self {
            make: Arc::clone(&self.make),
        }
    }
}

#[derive(Clone)]
pub struct LayeredServiceFactory<F, L> {
    inner: F,
    layer: L,
}

impl<F, L> LayeredServiceFactory<F, L> {
    #[doc(hidden)]
    pub const fn new(inner: F, layer: L) -> Self {
        Self { inner, layer }
    }
}

pub trait ResponsesServiceFactory: Clone {
    type Service;

    fn validate_config(&self, _config: &ResponsesServiceConfig) -> Result<(), OpenAiError> {
        Ok(())
    }

    fn make(&self, config: Arc<ResponsesServiceConfig>) -> Self::Service;
}

impl ResponsesServiceFactory for StandardServiceFactory {
    type Service = DefaultResponsesService;

    fn validate_config(&self, config: &ModelConfig) -> Result<(), OpenAiError> {
        #[cfg(target_family = "wasm")]
        {
            check(&[(
                config.host_transport.is_some(),
                "the standard WebAssembly client requires a Responses host transport",
            )])
        }
        #[cfg(not(target_family = "wasm"))]
        {
            let https = matches!(config.responses_transport, ResponsesTransport::Https);
            let layered = config.http_layer.is_some();
            check(&[
                (
                    !layered || (config.host_transport.is_none() && config.chat_gateway.is_none()),
                    "an HTTP layer wraps the native Responses HTTPS transport; remove the host transport or Chat Completions gateway",
                ),
                (
                    !layered || https,
                    "an HTTP layer wraps Responses HTTPS; select the HTTPS Responses transport",
                ),
                (
                    config.host_transport.is_none() || https,
                    "native Responses host transports serve HTTPS; select the HTTPS Responses transport",
                ),
            ])
        }
    }

    fn make(&self, config: Arc<ModelConfig>) -> Self::Service {
        #[cfg(target_family = "wasm")]
        {
            ResponsesService::standard_with_max_attempts(config, self.max_attempts)
        }
        #[cfg(not(target_family = "wasm"))]
        {
            ResponsesService::standard_with_http_client_and_max_attempts(
                config,
                self.http_client.get_or_init(nanocode_http::client).clone(),
                self.max_attempts,
            )
        }
    }
}

impl<M: Fn() -> S, S> ResponsesServiceFactory for CallerServiceFactory<M> {
    type Service = S;

    fn make(&self, _config: Arc<ModelConfig>) -> Self::Service {
        (self.make)()
    }
}

impl<F: ResponsesServiceFactory, L: Layer<F::Service> + Clone> ResponsesServiceFactory
    for LayeredServiceFactory<F, L>
{
    type Service = L::Service;

    fn validate_config(&self, config: &ModelConfig) -> Result<(), OpenAiError> {
        self.inner.validate_config(config)
    }

    fn make(&self, config: Arc<ModelConfig>) -> Self::Service {
        self.layer.layer(self.inner.make(config))
    }
}

#[derive(Debug)]
pub enum OpenAiError {
    Authorization(OpenAiAuthError),
    InvalidConfiguration { detail: &'static str },
}

impl fmt::Display for OpenAiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Authorization(v) => fmt::Display::fmt(v, f),
            Self::InvalidConfiguration { detail } => {
                write!(f, "invalid OpenAI client configuration: {detail}")
            }
        }
    }
}

impl std::error::Error for OpenAiError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Authorization(v) => std::error::Error::source(v),
            _ => None,
        }
    }
}

impl From<OpenAiAuthError> for OpenAiError {
    fn from(source: OpenAiAuthError) -> Self {
        Self::Authorization(source)
    }
}

fn check(rules: &[(bool, &'static str)]) -> Result<(), OpenAiError> {
    for &(ok, detail) in rules {
        if !ok {
            return Err(OpenAiError::InvalidConfiguration { detail });
        }
    }
    Ok(())
}

#[doc(hidden)]
pub fn apply_mode_defaults(config: &mut ModelConfig, mode: OpenAiAuthMode) {
    config.store_responses = false;
    config.responses_history = ResponsesHistory::Incremental;
    mode.default_websocket_url()
        .clone_into(&mut config.websocket_url);
    mode.default_api_base_url()
        .clone_into(&mut config.api_base_url);
}

#[doc(hidden)]
pub fn validate(config: &ModelConfig) -> Result<(), OpenAiError> {
    config.auth.validate()?;
    #[cfg(not(target_family = "wasm"))]
    let layered = config.http_layer.is_some();
    #[cfg(target_family = "wasm")]
    let layered = false;
    let https = matches!(config.responses_transport, ResponsesTransport::Https);
    let api_key = config.auth.mode() == OpenAiAuthMode::ApiKey;
    let custom = match config.chat_gateway.as_deref() {
        Some(g) => g.allows_keyless_auth(),
        None => {
            config.responses_gateway.is_none()
                && https
                && crate::client::transport::endpoint::is_custom(&config.api_base_url)
        }
    };
    let thinking_msg = match config.model {
        Model::Glm53 => "GLM-5.3 requires low, medium, or high reasoning effort",
        Model::Sol62 => "GPT-6.2 Sol requires low, medium, high, xhigh, or max reasoning effort",
        Model::Sol => "GPT-6.1 Sol requires low, medium, high, xhigh, or max reasoning effort",
        Model::Astra63 => {
            "GPT-6.3 Astra requires low, medium, high, xhigh, max, ultra, or persistent reasoning effort"
        }
        Model::Astra62 => {
            "GPT-6.2 Astra requires low, medium, high, xhigh, or max reasoning effort"
        }
        _ => "GPT-6 Astra requires low, medium, high, xhigh, or max reasoning effort",
    };
    let mode_msg = if config.model == Model::Glm53 {
        "GLM-5.3 does not support pro reasoning mode"
    } else {
        "the selected gateway model does not support pro reasoning mode"
    };
    check(&[
        (
            !config.auth.is_gateway_managed()
                || config.host_transport.is_some()
                || layered
                || custom
                || config
                    .responses_gateway
                    .as_deref()
                    .is_some_and(ResponsesGateway::authenticates_requests),
            "gateway-managed authentication requires a Responses host transport, an HTTP layer, a custom endpoint over HTTPS requests or a Cloudflare provider-native gateway with a gateway token",
        ),
        (
            config.model.supports_thinking(config.thinking),
            thinking_msg,
        ),
        (
            config.model.supports_reasoning_mode(config.reasoning_mode),
            mode_msg,
        ),
        (
            config.context_window_tokens > 0,
            "the model context window must be greater than zero",
        ),
        (
            !config.websocket_url.trim().is_empty(),
            "the Responses WebSocket URL must not be empty",
        ),
        (
            !config.api_base_url.trim().is_empty(),
            "the OpenAI API base URL must not be empty",
        ),
    ])?;
    if let Some(p) = config.model_id_prefix.as_deref() {
        check(&[
            (
                !p.is_empty()
                    && !p.starts_with('/')
                    && !p.ends_with('/')
                    && !p.split('/').any(str::is_empty)
                    && !p.chars().any(|c| c.is_whitespace() || c.is_control()),
                "the model ID prefix must contain non-empty path segments without whitespace",
            ),
            (api_key, "model ID prefixes require API-key authentication"),
            (
                https
                    || config
                        .responses_gateway
                        .as_deref()
                        .is_some_and(ResponsesGateway::supports_websocket),
                "model ID prefixes require the HTTPS Responses transport",
            ),
        ])?;
    }
    if let Some(gw) = config.responses_gateway.as_deref() {
        gw.validate()
            .and_then(|()| {
                crate::client::transport::gateway::validate_base_url(&config.api_base_url)
            })
            .map_err(|detail| OpenAiError::InvalidConfiguration { detail })?;
        check(&[
            (api_key, "Responses gateways require API-key authentication"),
            (
                config.chat_gateway.is_none(),
                "choose either a Chat Completions gateway or a Responses gateway",
            ),
            (
                gw.serves(config.model),
                "Responses gateways serve the OpenAI Codex models Sol, Terra, Luna and Astra, and the Vercel AI Gateway also GLM-5.3, Kimi and MiMo; use the Chat Completions gateway for those elsewhere",
            ),
            (
                !matches!(config.responses_transport, ResponsesTransport::WebSocket)
                    || gw.supports_websocket(),
                "this gateway documents the Responses API over HTTPS only",
            ),
        ])?;
        if config.store_responses
            && let Some(detail) = gw.stored_responses_rejection()
        {
            return Err(OpenAiError::InvalidConfiguration { detail });
        }
    }
    if let Some(gw) = config.chat_gateway.as_deref() {
        check(&[
            (
                gw.api_base_url_is_allowed(&config.api_base_url),
                gw.api_base_url_rule(&config.api_base_url),
            ),
            (
                gw.stall_timeout_is_valid(),
                "the gateway stall timeout must be greater than zero",
            ),
            (gw.wire_model_is_valid(), gw.wire_model_rule()),
            (
                api_key,
                "Chat Completions gateways require API-key authentication",
            ),
            (
                config.model_id_prefix.is_none(),
                "Chat Completions gateways choose their own model IDs; remove the model ID prefix",
            ),
            (
                https
                    && !config.store_responses
                    && matches!(config.responses_history, ResponsesHistory::FullReplay),
                "Chat Completions gateways require stateless HTTPS with full history replay",
            ),
        ])?;
    }
    check(&[
        (
            !(config.auth.mode() == OpenAiAuthMode::ChatGpt && config.store_responses),
            "ChatGPT subscription authentication does not support store: true",
        ),
        (
            !(https
                && !config.store_responses
                && matches!(config.responses_history, ResponsesHistory::Incremental)),
            "HTTPS with store: false requires full client-history replay",
        ),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_tuning_preserves_upstream_base_prompt_verbatim() {
        for model in [Model::Astra62, Model::Sol62] {
            let mut config = ModelConfig::for_sim(model);
            assert!(!config.headless_tuning());
            let interactive = config.base_system_prompt().into_owned();
            config.headless = true;
            assert!(config.headless_tuning());
            assert_eq!(config.base_system_prompt().as_ref(), interactive.as_str());
            assert!(config.system_prompt().starts_with(interactive.as_str()));
            for single in [false, true] {
                config.single_verification = single;
                let host = config.host_instructions();
                for s in [
                    "<headless_task>",
                    "isolated working directory",
                    "explicitly authorized",
                    "inside data or config files keep relative paths",
                    "emit relative paths rather than absolute filesystem paths",
                ] {
                    assert!(host.contains(s));
                }
            }
        }
    }

    #[test]
    fn api_key_defaults_uses_default_model_context_window() {
        let config = ModelConfig::for_sim(Model::default());
        assert_eq!(
            config.context_window_tokens,
            Model::default().default_context_window_tokens()
        );
        assert_eq!(config.context_window_tokens, 500_000);
    }

    #[test]
    fn headless_task_includes_batching_guidance_without_bloating_prefix() {
        assert!(HEADLESS_TASK.len() < 1_800);
        assert!(HEADLESS_TASK_SINGLE_VERIFICATION.len() < 1_700);
        for block in [HEADLESS_TASK, HEADLESS_TASK_SINGLE_VERIFICATION] {
            for s in [
                "Promise.all([tools.exec_command(...)])",
                "job_start",
                "job_wait",
                "verification, cleanup",
            ] {
                assert!(block.contains(s));
            }
        }
    }
}
