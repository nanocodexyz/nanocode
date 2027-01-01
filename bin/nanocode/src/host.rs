use crate::{
    cli::{GatewayArg, GatewayArgs, RemoteArgs, RunnerModeArg},
    custom_endpoint::{
        self,
        resolve::{AnthropicEndpoint, OpenAiEndpoint},
    },
    opencode_go::{Api, OpenCodeGo},
    openrouter::OpenRouter,
    tempo::Tempo,
};
use nanocode::{
    ClaudeHarness, ClaudeModel, CodexHarness, HarnessFamily, Model, ModelSelection, Nanocode,
    OpenAi, Runner, RunnerServerConfig, ServiceTier, Thinking,
    agent::{Agent, AgentEvents},
    antigravity::{AntigravityHarness, FAMILY, GoogleBuilder},
    claude::ClaudeClient,
    codex::{
        OpenAiAuth, OpenAiBuilder,
        transport::{ApiFormat, ResponsesGateway, ResponsesHistory, ResponsesTransport},
    },
    durability::SessionStore,
    freehand::FreehandBuilder,
    gates::Extract,
    pi::PiBuilder,
};
use std::{
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};
pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;
type WarmUp = Pin<Box<dyn std::future::Future<Output = ()> + Send>>;
pub(crate) type Answer = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;
pub(crate) type Notices = Pin<Box<dyn nanocode_sync::Stream<Item = String> + Send>>;
pub(crate) type Listing = Arc<nanocode_sync::SetOnce<std::result::Result<Listed, String>>>;
pub(crate) struct Listed {
    pub(crate) models: Vec<Model>,
    pub(crate) windows: Vec<(Model, u64)>,
}
#[derive(Clone)]
enum Served {
    Fixed(Arc<[Model]>),
    Listed(String, Listing),
}
#[derive(Clone)]
struct WindowLookup {
    listed: Option<Listing>,
    go: Option<OpenCodeGo>,
    openrouter: Option<OpenRouter>,
}
impl WindowLookup {
    fn get(&self, model: &str) -> Option<u64> {
        listed_window(self.listed.as_ref(), model)
            .or_else(|| self.go.as_ref().and_then(|g| g.window(model)))
            .or_else(|| self.openrouter.as_ref().and_then(|o| o.window(model)))
    }
}
#[derive(Clone, Default)]
pub struct ModelClients {
    openai: Option<Arc<dyn Fn() -> OpenAiBuilder + Send + Sync>>,
    native_openai: Option<Arc<dyn Fn() -> OpenAiBuilder + Send + Sync>>,
    claude: Option<Arc<dyn Fn() -> ClaudeClient + Send + Sync>>,
    warm_up: Option<Arc<dyn Fn() -> WarmUp + Send + Sync>>,
    status: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
    notices: Option<Arc<dyn Fn() -> Notices + Send + Sync>>,
    answer: Option<Answer>,
    panel: Option<PanelSource>,
    tool_environment: Vec<(String, String)>,
    mcp_servers: Vec<(String, nanocode::tools::mcp::McpServer)>,
    models: Option<Served>,
    custom_claude_endpoint: Option<AnthropicEndpoint>,
    subscriptions_only: bool,
    custom_openai: Option<OpenAiEndpoint>,
    session_endpoint: bool,
    unlisted: Option<HarnessFamily>,
    tempo: Option<Tempo>,
    opencode_go: Option<OpenCodeGo>,
    openrouter: Option<OpenRouter>,
    offline: Option<crate::offline::OfflineServer>,
}
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Route {
    #[default]
    Native,
    Tempo,
    Boundless,
    OpenCodeGo,
    OpenRouter,
    Offline,
}
impl Route {
    pub const fn provider(self) -> Option<&'static str> {
        match self {
            Self::Native => None,
            Self::Tempo => Some(Tempo::NAME),
            Self::Boundless => Some(Tempo::BOUNDLESS),
            Self::OpenCodeGo => Some(OpenCodeGo::NAME),
            Self::OpenRouter => Some(OpenRouter::NAME),
            Self::Offline => Some(crate::offline::PROVIDER_NAME),
        }
    }
    pub fn of(provider: Option<&str>) -> Result<Self> {
        match provider {
            None => Ok(Self::Native),
            Some(Tempo::NAME) => Ok(Self::Tempo),
            Some(Tempo::BOUNDLESS) => Ok(Self::Boundless),
            Some(OpenCodeGo::NAME) => Ok(Self::OpenCodeGo),
            Some(OpenRouter::NAME) => Ok(Self::OpenRouter),
            Some(crate::offline::PROVIDER_NAME) => Ok(Self::Offline),
            Some(other) => Err(format!("this build does not route models through {other}").into()),
        }
    }
    pub fn label(self, model: &ModelSelection) -> String {
        match self {
            Self::Native => model.to_string(),
            Self::Tempo => format!("{}{model}", Tempo::PREFIX),
            Self::Boundless => format!("{}{}/{model}", Tempo::PREFIX, Tempo::BOUNDLESS),
            Self::OpenCodeGo => format!("{}{model}", OpenCodeGo::PREFIX),
            Self::OpenRouter => format!("{}{model}", OpenRouter::PREFIX),
            Self::Offline => crate::offline::MODEL_ID.to_owned(),
        }
    }
}
pub fn follows_harness(
    clients: &ModelClients,
    route: Route,
    model: &ModelSelection,
    family: &HarnessFamily,
) -> bool {
    match route {
        Route::Native if model.family().as_str() == FAMILY || family.as_str() == FAMILY => false,
        Route::Tempo | Route::Boundless if family.as_str() == nanocode::freehand::FAMILY => true,
        _ if family.as_str() == nanocode::freehand::FAMILY => false,
        Route::Native if family.as_str() == nanocode::pi::FAMILY => true,
        Route::Native if *family == HarnessFamily::Claude && model.is_openai_model() => {
            matches!(custom_endpoint::claude_openai(clients), Ok(Some(_)))
        }
        Route::Native if *family == HarnessFamily::Codex && model.is_anthropic_model() => {
            matches!(custom_endpoint::codex_anthropic(clients), Ok(Some(_)))
        }
        Route::Native => true,
        Route::Tempo => {
            model.as_claude().is_none() && model.as_codex().is_none_or(|m| !Model::ALL.contains(&m))
        }
        Route::Offline => *family == HarnessFamily::Codex || *family == HarnessFamily::Claude,
        Route::Boundless | Route::OpenCodeGo | Route::OpenRouter => false,
    }
}
fn native_model(model: &ModelSelection) -> bool {
    model.family().as_str() == FAMILY
        || model.as_str().parse::<ClaudeModel>().is_ok()
        || Model::known(model.as_str()).is_some_and(|k| Model::ALL.contains(&k))
}
pub fn on_harness(model: &ModelSelection, family: &HarnessFamily) -> ModelSelection {
    let moved = ModelSelection::new(family.clone(), model.as_str());
    if family.as_str() == nanocode::freehand::FAMILY {
        return moved;
    }
    match (
        moved.as_codex().filter(|k| !k.is_custom()),
        moved.as_claude(),
    ) {
        (Some(m), _) => ModelSelection::Codex(m),
        (_, Some(m)) => ModelSelection::Claude(m),
        _ => moved,
    }
}
pub(crate) fn harness_mismatch(
    route: Route,
    model: &ModelSelection,
    family: &HarnessFamily,
) -> String {
    if family.as_str() == nanocode::freehand::FAMILY {
        return format!(
            "the freehand harness runs only on Tempo models and {} is not one; choose a {}<model>, such as {}gpt-6.2-sol",
            route.label(model),
            Tempo::PREFIX,
            Tempo::PREFIX
        );
    }
    format!(
        "model {} does not belong to the {family} harness",
        route.label(model)
    )
}
pub(crate) fn spend_cap(
    value: Option<&str>,
    model: &ModelSelection,
) -> Result<Option<nanocode::UsdAmount>> {
    let Some(value) = value else { return Ok(None) };
    if model.family().as_str() != nanocode::freehand::FAMILY {
        return Err("--spend-cap applies to the freehand harness".into());
    }
    serde_json::from_value(serde_json::Value::from(value.trim_start_matches('$')))
        .map(Some)
        .map_err(|e| format!("--spend-cap: {e}").into())
}
#[derive(Clone)]
struct PanelSource {
    command: &'static str,
    about: &'static str,
    panel: Arc<dyn Fn() -> Option<Panel> + Send + Sync>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Panel {
    pub title: String,
    pub rows: Vec<Vec<String>>,
    pub accent: Vec<usize>,
    pub refresh: bool,
}
impl Panel {
    pub(crate) fn widths(&self) -> Vec<usize> {
        let mut widths = Vec::new();
        for row in &self.rows {
            widths.resize(widths.len().max(row.len()), 0);
            for (w, cell) in widths.iter_mut().zip(row) {
                *w = (*w).max(cell.chars().count());
            }
        }
        widths
    }
    pub(crate) fn aligned(&self) -> Vec<Vec<String>> {
        let widths = self.widths();
        let numeric: Vec<bool> = (0..widths.len())
            .map(|col| {
                self.rows
                    .iter()
                    .filter_map(|r| r.get(col))
                    .filter(|c| !c.is_empty())
                    .all(|c| c.starts_with(|ch: char| ch.is_ascii_digit()))
            })
            .collect();
        self.rows
            .iter()
            .map(|row| {
                row.iter()
                    .zip(widths.iter().zip(&numeric))
                    .map(|(cell, (w, num))| {
                        if *num {
                            format!("{cell:>w$}")
                        } else {
                            format!("{cell:<w$}")
                        }
                    })
                    .collect()
            })
            .collect()
    }
}
impl ModelClients {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    #[must_use]
    pub fn openai(mut self, f: impl Fn() -> OpenAiBuilder + Send + Sync + 'static) -> Self {
        self.openai = Some(Arc::new(f));
        self
    }
    #[must_use]
    pub(crate) fn native_openai(
        mut self,
        f: impl Fn() -> OpenAiBuilder + Send + Sync + 'static,
    ) -> Self {
        self.native_openai = Some(Arc::new(f));
        self
    }
    pub(crate) const fn has_native_openai(&self) -> bool {
        self.native_openai.is_some()
    }
    #[must_use]
    pub fn claude(mut self, f: impl Fn() -> ClaudeClient + Send + Sync + 'static) -> Self {
        self.claude = Some(Arc::new(f));
        self
    }
    pub(crate) fn subscriptions(mut self, dir: PathBuf) -> Self {
        self.subscriptions_only = true;
        let auth = OpenAiAuth::chatgpt_in(dir.clone());
        self.openai(move || OpenAi::builder(auth.clone()))
            .claude(move || ClaudeClient::subscription_in(dir.clone()))
    }
    pub(crate) fn check_auth_model(&self, route: Route, model: &ModelSelection) -> Result<()> {
        if self.subscriptions_only
            && !(route == Route::Native
                && (model.as_claude().is_some()
                    || model.as_codex().is_some_and(|m| !m.is_custom())))
        {
            return Err(
                "--auth-home requires a native Codex or Claude model on its own harness".into(),
            );
        }
        if route == Route::Native
            && model.family() == HarnessFamily::Codex
            && model.is_anthropic_model()
            && let Some(src) = custom_endpoint::anthropic_bearer_source(self)
        {
            return Err(format!("{src} uses Bearer authentication, which the Codex harness cannot send to an Anthropic endpoint; use --harness claude or set an Anthropic API key").into());
        }
        if !self.session_endpoint {
            return Ok(());
        }
        if route != Route::Native {
            return Err(format!(
                "model {} does not use the configured --base-url endpoint",
                route.label(model)
            )
            .into());
        }
        let fam = model.family();
        if self.custom_claude_endpoint.is_some() {
            if fam != HarnessFamily::Claude
                && !(fam == HarnessFamily::Codex && model.is_anthropic_model())
            {
                return Err(
                    format!("model {model} on the {fam} harness cannot use --base-url with --api-format anthropic; use --harness claude").into(),
                );
            }
        } else if let Some(ep) = &self.custom_openai {
            let allowed = match ep.format {
                ApiFormat::OpenAiChat => fam == HarnessFamily::Codex,
                ApiFormat::OpenAiResponses => {
                    (fam == HarnessFamily::Codex && !model.is_anthropic_model())
                        || (fam == HarnessFamily::Claude && model.as_claude().is_none())
                        || (fam.as_str() == nanocode::pi::FAMILY
                            && nanocode::pi::ProviderKind::for_model(model.as_str())
                                == nanocode::pi::ProviderKind::OpenAi)
                }
                ApiFormat::Anthropic => false,
            };
            if !allowed {
                return Err(format!(
                    "model {model} on the {fam} harness cannot use --base-url with --api-format {}; choose a compatible model or harness",
                    ep.format
                )
                .into());
            }
        }
        Ok(())
    }
    #[must_use]
    pub fn openai_endpoint(
        self,
        base_url: impl Into<String>,
        layer: impl nanocode::http::Layer + Clone,
    ) -> Self {
        let base_url = base_url.into();
        self.openai(move || {
            OpenAi::builder(OpenAiAuth::gateway_managed())
                .api_base_url(base_url.clone())
                .transport(ResponsesTransport::Https)
                .http_layer(layer.clone())
        })
    }
    #[must_use]
    pub fn claude_endpoint(
        self,
        messages_url: impl Into<String>,
        layer: impl nanocode::http::Layer + Clone,
    ) -> Self {
        let url = messages_url.into();
        self.claude(move || {
            ClaudeClient::with_auth_headers(Default::default(), url.clone(), Default::default())
                .with_http_layer(layer.clone())
        })
    }
    #[must_use]
    pub fn warm_up<F: std::future::Future<Output = ()> + Send + 'static>(
        mut self,
        f: impl Fn() -> F + Send + Sync + 'static,
    ) -> Self {
        self.warm_up = Some(Arc::new(move || Box::pin(f()) as WarmUp));
        self
    }
    #[must_use]
    pub fn status(mut self, f: impl Fn() -> Option<String> + Send + Sync + 'static) -> Self {
        self.status = Some(Arc::new(f));
        self
    }
    #[must_use]
    pub fn notices<S: nanocode_sync::Stream<Item = String> + Send + 'static>(
        mut self,
        f: impl Fn() -> S + Send + Sync + 'static,
    ) -> Self {
        self.notices = Some(Arc::new(move || Box::pin(f()) as Notices));
        self
    }
    #[must_use]
    pub fn answer(mut self, f: impl Fn(&str) -> Option<String> + Send + Sync + 'static) -> Self {
        self.answer = Some(Arc::new(f));
        self
    }
    #[must_use]
    pub fn panel(
        mut self,
        command: &'static str,
        about: &'static str,
        panel: impl Fn() -> Option<Panel> + Send + Sync + 'static,
    ) -> Self {
        self.panel = Some(PanelSource {
            command,
            about,
            panel: Arc::new(panel),
        });
        self
    }
    #[must_use]
    pub fn tool_environment(
        mut self,
        vars: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    ) -> Self {
        self.tool_environment
            .extend(vars.into_iter().map(|(k, v)| (k.into(), v.into())));
        self
    }
    pub fn mcp_server_names(&self) -> impl Iterator<Item = &str> {
        self.mcp_servers.iter().map(|(n, _)| n.as_str())
    }
    #[must_use]
    pub fn mcp_server(
        mut self,
        name: impl Into<String>,
        server: nanocode::tools::mcp::McpServer,
    ) -> Self {
        self.mcp_servers.push((name.into(), server));
        self
    }
    #[must_use]
    pub(crate) fn replace_mcp_server(
        mut self,
        name: impl Into<String>,
        server: nanocode::tools::mcp::McpServer,
    ) -> Self {
        let name = name.into();
        self.mcp_servers.retain(|(existing, _)| existing != &name);
        self.mcp_servers.push((name, server));
        self
    }
    fn windows(&self) -> WindowLookup {
        WindowLookup {
            listed: match &self.models {
                Some(Served::Listed(_, l)) => Some(Arc::clone(l)),
                _ => None,
            },
            go: self.opencode_go.clone(),
            openrouter: self.openrouter.clone(),
        }
    }
    #[must_use]
    pub(crate) fn context_window_for(&self, model: &ModelSelection) -> u64 {
        if let Some(tokens) = self.windows().get(model.as_str()) {
            return tokens;
        }
        if let Some(codex) = model.as_codex() {
            return codex.default_context_window_tokens();
        }
        let fam = model.family();
        if fam == HarnessFamily::Claude {
            nanocode::claude::default_context_window_tokens(model.as_str())
        } else if fam.as_str() == FAMILY {
            nanocode::antigravity::Profile::for_model(model.as_str()).context_window
        } else if fam.as_str() == nanocode::pi::FAMILY {
            nanocode::pi::default_context_window(model.as_str())
        } else if fam.as_str() == nanocode::freehand::FAMILY {
            nanocode::freehand::default_context_window(model.as_str())
        } else {
            Model::default().default_context_window_tokens()
        }
    }
    #[must_use]
    pub fn models(mut self, models: impl IntoIterator<Item = Model>) -> Self {
        self.models = Some(Served::Fixed(models.into_iter().collect()));
        self
    }
    #[must_use]
    pub(crate) fn listing(mut self, url: String, listing: Listing) -> Self {
        self.models = Some(Served::Listed(url, listing));
        self
    }
    pub(crate) async fn listed(&self) -> Result<()> {
        if let Some(go) = &self.opencode_go {
            go.load().await?;
        }
        if let Some(or) = &self.openrouter {
            or.load().await?;
        }
        match &self.models {
            Some(Served::Listed(_, l)) => {
                custom_endpoint::wait_listing(l).await.map_err(Into::into)
            }
            _ => Ok(()),
        }
    }
    #[must_use]
    pub(crate) fn unlisted_models(mut self, family: HarnessFamily) -> Self {
        self.unlisted = Some(family);
        self
    }
    #[must_use]
    pub(crate) fn with_custom_claude_endpoint(mut self, ep: AnthropicEndpoint) -> Self {
        self.custom_claude_endpoint = Some(ep);
        self
    }
    pub(crate) const fn custom_claude_endpoint(&self) -> Option<&AnthropicEndpoint> {
        self.custom_claude_endpoint.as_ref()
    }
    #[must_use]
    pub(crate) const fn for_session_endpoint(mut self) -> Self {
        self.session_endpoint = true;
        self
    }
    pub(crate) const fn has_session_endpoint(&self) -> bool {
        self.session_endpoint
    }
    #[must_use]
    pub(crate) fn custom_openai(mut self, ep: OpenAiEndpoint) -> Self {
        self.custom_openai = Some(ep);
        self
    }
    pub(crate) const fn custom_openai_endpoint(&self) -> Option<&OpenAiEndpoint> {
        self.custom_openai.as_ref()
    }
    pub(crate) const fn has_custom_claude_endpoint(&self) -> bool {
        self.custom_claude_endpoint.is_some()
    }
    pub(crate) fn codex_listing_url(&self) -> Option<&str> {
        match &self.models {
            Some(Served::Listed(url, _)) => Some(url),
            _ => None,
        }
    }
    pub(crate) fn codex_models(&self) -> Option<std::result::Result<&[Model], String>> {
        Some(match self.models.as_ref()? {
            Served::Fixed(m) => Ok(m),
            Served::Listed(url, l) => match l.get() {
                None => Err(format!("listing models from {url}…")),
                Some(Err(e)) => Err(e.clone()),
                Some(Ok(listed)) => Ok(&listed.models),
            },
        })
    }
    pub(crate) fn default_model(
        &self,
        family: Option<&HarnessFamily>,
    ) -> std::result::Result<ModelSelection, String> {
        if family.is_some_and(|f| f.as_str() == nanocode::freehand::FAMILY) {
            return Err(format!(
                "the freehand harness runs only on Tempo models; name one with --model {}<model>, such as {}gpt-6.2-sol",
                Tempo::PREFIX,
                Tempo::PREFIX
            ));
        }
        let is_codex = family.is_none_or(|f| *f == HarnessFamily::Codex);
        if self.has_native_openai() && is_codex {
            return Ok(HarnessFamily::Codex.default_model());
        }
        let models = self.codex_models().filter(|_| is_codex).transpose()?;
        Ok(match (&self.models, models) {
            (Some(Served::Listed(url, _)), Some(models)) => {
                let default = HarnessFamily::Codex.default_model();
                match models {
                    [m] => ModelSelection::Codex(*m),
                    _ if models.iter().any(|m| m.as_str() == default.as_str()) => default,
                    _ => {
                        return Err(format!(
                            "cannot choose a default model from {url}; use -m <model> or 'nanocode default model <model>'"
                        ));
                    }
                }
            }
            (_, Some([m, ..])) => ModelSelection::Codex(*m),
            _ => family.unwrap_or(&HarnessFamily::Claude).default_model(),
        })
    }
    #[must_use]
    pub(crate) fn tempo(mut self, tempo: Tempo) -> Self {
        self.tempo = Some(tempo);
        self
    }
    pub(crate) const fn tempo_models(&self) -> Option<&Tempo> {
        self.tempo.as_ref()
    }
    #[must_use]
    pub(crate) fn opencode_go(mut self, go: OpenCodeGo) -> Self {
        self.opencode_go = Some(go);
        self
    }
    pub(crate) const fn opencode_go_models(&self) -> Option<&OpenCodeGo> {
        self.opencode_go.as_ref()
    }
    #[must_use]
    pub(crate) fn openrouter(mut self, or: OpenRouter) -> Self {
        self.openrouter = Some(or);
        self
    }
    pub(crate) const fn openrouter_models(&self) -> Option<&OpenRouter> {
        self.openrouter.as_ref()
    }
    #[must_use]
    pub(crate) fn offline(mut self, server: crate::offline::OfflineServer) -> Self {
        self.offline = Some(server);
        self
    }
    pub(crate) const fn serves_route(&self, route: Route) -> bool {
        match route {
            Route::Native => true,
            Route::Tempo | Route::Boundless => self.tempo.is_some(),
            Route::OpenCodeGo => self.opencode_go.is_some(),
            Route::OpenRouter => self.openrouter.is_some(),
            Route::Offline => self.offline.is_some(),
        }
    }
    pub(crate) fn resolve(&self, value: &str) -> Result<(Route, ModelSelection)> {
        let value = value.trim();
        if crate::offline::is_offline_name(value) {
            return Ok((Route::Offline, crate::offline::model()));
        }
        if let Some(id) = value.strip_prefix(OpenCodeGo::PREFIX) {
            let go = self.opencode_go.as_ref().ok_or_else(|| {
                format!(
                    "{value} runs on OpenCode Go; set OPENCODE_API_KEY to your OpenCode Go API key"
                )
            })?;
            return Ok((Route::OpenCodeGo, go.model(id.trim())?));
        }
        if let Some(id) = value.strip_prefix(OpenRouter::PREFIX) {
            let or = self.openrouter.as_ref().ok_or_else(|| {
                format!(
                    "{value} runs on OpenRouter; set OPENROUTER_API_KEY to your OpenRouter API key"
                )
            })?;
            return Ok((Route::OpenRouter, or.model(id.trim())?));
        }
        let Some(id) = value.strip_prefix(Tempo::PREFIX) else {
            return Ok((Route::Native, self.parse_model(value)?));
        };
        if self.tempo.is_none() {
            return Err(format!(
                "{value} runs on the Tempo gateway, which this build does not offer"
            )
            .into());
        }
        let id = id.trim();
        if id.is_empty() {
            return Err(format!(
                "name a model after {}, such as {}claude-opus-5-5",
                Tempo::PREFIX,
                Tempo::PREFIX
            )
            .into());
        }
        if let Some(id) = id
            .strip_prefix(Tempo::BOUNDLESS)
            .and_then(|s| s.strip_prefix('/'))
        {
            let id = id.trim();
            if id.is_empty() {
                return Err(format!(
                    "name a model after {}{}/, such as {}{}/z-ai/glm-5.3-flash",
                    Tempo::PREFIX,
                    Tempo::BOUNDLESS,
                    Tempo::PREFIX,
                    Tempo::BOUNDLESS
                )
                .into());
            }
            return Ok((Route::Boundless, Tempo::boundless_model(id)));
        }
        Ok((Route::Tempo, Tempo::model(id)))
    }
    pub fn parse_model(&self, value: &str) -> Result<ModelSelection> {
        let trimmed = value.trim();
        if self.session_endpoint && !trimmed.is_empty() {
            if self.custom_claude_endpoint.is_some() {
                return Ok(claude_model(trimmed).map_or_else(
                    || ModelSelection::new(HarnessFamily::Claude, trimmed),
                    ModelSelection::Claude,
                ));
            }
            if self.custom_openai.is_some() {
                return Ok(Model::known(trimmed).map_or_else(
                    || ModelSelection::new(HarnessFamily::Codex, trimmed),
                    ModelSelection::Codex,
                ));
            }
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("gemini-") {
            return Ok(AntigravityHarness::selection(lower));
        }
        let listed = self.listed_model(value);
        let decided = self.codex_models().is_none_or(|s| s.is_ok())
            || (self.unlisted == Some(HarnessFamily::Codex)
                && trimmed.parse::<ClaudeModel>().is_err());
        match &self.unlisted {
            Some(family) if listed.is_err() && decided && !trimmed.is_empty() => {
                Ok(ModelSelection::new(family.clone(), trimmed))
            }
            _ => listed,
        }
    }
    fn listed_model(&self, value: &str) -> Result<ModelSelection> {
        let Some(served) = self.codex_models() else {
            return parse_model(value);
        };
        let served = served?;
        let value = value.trim();
        if let Some(m) = served
            .iter()
            .find(|m| m.as_str() == value || Model::known(value) == Some(**m))
        {
            return Ok(ModelSelection::Codex(*m));
        }
        if let Some(m) = claude_model(value) {
            return Ok(ModelSelection::Claude(m));
        }
        Err(unknown_model(value, self))
    }
    pub(crate) fn panel_command(&self) -> Option<(&'static str, &'static str)> {
        self.panel.as_ref().map(|s| (s.command, s.about))
    }
    pub(crate) fn render_panel(&self) -> Option<Panel> {
        self.panel.as_ref().and_then(|s| (s.panel)())
    }
    pub(crate) fn answering(&self) -> Option<Answer> {
        self.answer.clone()
    }
    pub(crate) fn notifying(&self) -> Option<Notices> {
        self.notices.as_ref().map(|n| n())
    }
    pub(crate) fn describe(&self) -> Option<String> {
        self.status.as_ref()?()
    }
    pub(crate) fn warming(&self) -> Option<WarmUp> {
        self.warm_up.as_ref().map(|w| w())
    }
    pub(crate) const fn supplies_openai(&self) -> bool {
        self.openai.is_some()
    }
    pub(crate) const fn supplies_claude(&self) -> bool {
        self.claude.is_some()
    }
    pub(crate) const fn reports_spend(&self) -> bool {
        self.panel.is_some() || self.status.is_some() || self.notices.is_some()
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Subagents {
    Off,
    NativeModels,
    AllModels,
}
#[derive(Clone)]
pub struct HostConfig {
    pub workspace: PathBuf,
    pub store: Option<SessionStore>,
    pub gates: Option<nanocode_agent_host::GateLogs>,
    pub subagents: Subagents,
    pub runners: Vec<Runner>,
    pub runner_servers: Vec<RunnerServerConfig>,
    pub gateway: Option<Gateway>,
    pub google: crate::cli::GoogleArgs,
    pub clients: ModelClients,
    pub headless: bool,
    pub cyber_access_program: Option<nanocode::codex::CyberAccessProgram>,
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u32>,
    pub spend_cap: Option<nanocode::UsdAmount>,
    pub compact_instructions: bool,
    pub codex_direct: bool,
    pub direct_tools: Vec<String>,
    pub codesign: bool,
    pub no_reasoning_replay: bool,
    pub tool_output_token_limit: Option<usize>,
    pub lean_tool_arguments: bool,
    pub working_state: Option<nanocode::oai::session::working_state::WorkingStatePolicy>,
    pub hedge: nanocode::hedge::HedgePolicy,
}
#[derive(Clone)]
pub struct Gateway {
    route: ResponsesGateway,
    auth: OpenAiAuth,
    credential: &'static str,
    base_url: String,
}
impl Gateway {
    pub fn serves(&self, model: &ModelSelection) -> bool {
        model.as_codex().is_none_or(|m| self.route.serves(m))
    }
    pub fn check(&self, model: &ModelSelection) -> Result<()> {
        if self.serves(model) {
            return Ok(());
        }
        let served = ModelSelection::for_family(HarnessFamily::Codex)
            .filter(|c| self.serves(c))
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        Err(format!(
            "{model} is not available through the {} gateway; choose one of {served} or a Claude model",
            self.route.name()
        )
        .into())
    }
    pub const fn name(&self) -> &'static str {
        self.route.name()
    }
    pub fn compacts(&self, model: &ModelSelection) -> bool {
        model.as_codex().is_none() || self.route.supports_inline_compaction()
    }
    pub fn describe(&self) -> String {
        format!(
            "Codex via {} {} · credential {}",
            self.route.name(),
            self.base_url,
            self.credential
        )
    }
}
fn env_secret(name: &'static str) -> Option<(&'static str, String)> {
    std::env::var(name)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(|v| (name, v))
}
pub fn gateway(args: &GatewayArgs) -> Result<Option<Gateway>> {
    let Some(kind) = args.gateway else {
        return Ok(None);
    };
    let kname = match kind {
        GatewayArg::Openrouter => "openrouter",
        GatewayArg::Vercel => "vercel",
        GatewayArg::Cloudflare => "cloudflare",
        GatewayArg::CloudflareGateway => "cloudflare-gateway",
    };
    let nonempty = |opt: &Option<String>| opt.clone().filter(|v| !v.trim().is_empty());
    let account = || {
        nonempty(&args.cloudflare_account).ok_or_else(|| {
            format!("--gateway {kname} needs --cloudflare-account or CLOUDFLARE_ACCOUNT_ID")
        })
    };
    let missing = |names: &str| -> Error {
        format!("--gateway {kname} needs {names} in the environment").into()
    };
    let (mut route, auth, credential) = match kind {
        GatewayArg::Openrouter => {
            let (n, k) =
                env_secret("OPENROUTER_API_KEY").ok_or_else(|| missing("OPENROUTER_API_KEY"))?;
            (ResponsesGateway::openrouter(), OpenAiAuth::api_key(k), n)
        }
        GatewayArg::Vercel => {
            let (n, k) = env_secret("AI_GATEWAY_API_KEY")
                .or_else(|| env_secret("VERCEL_OIDC_TOKEN"))
                .ok_or_else(|| missing("AI_GATEWAY_API_KEY or VERCEL_OIDC_TOKEN"))?;
            (ResponsesGateway::vercel(), OpenAiAuth::api_key(k), n)
        }
        GatewayArg::Cloudflare => {
            let (n, k) = env_secret("CLOUDFLARE_API_TOKEN")
                .ok_or_else(|| missing("CLOUDFLARE_API_TOKEN"))?;
            let mut r = ResponsesGateway::cloudflare(account()?);
            if let Some(gw) = nonempty(&args.cloudflare_gateway) {
                r = r.gateway_id(gw);
            }
            (r, OpenAiAuth::api_key(k), n)
        }
        GatewayArg::CloudflareGateway => {
            let gw = nonempty(&args.cloudflare_gateway).ok_or(
                "--gateway cloudflare-gateway needs --cloudflare-gateway or CLOUDFLARE_GATEWAY_ID",
            )?;
            let mut r = ResponsesGateway::cloudflare_gateway(account()?, gw);
            let gw_tok = env_secret("CF_AIG_TOKEN");
            if let Some((_, tok)) = &gw_tok {
                r = r.gateway_token(tok.clone());
            }
            match (
                env_secret("OPENAI_API_KEY"),
                gw_tok,
                env_secret("CLOUDFLARE_API_TOKEN"),
            ) {
                (Some((n, k)), _, _) | (None, None, Some((n, k))) => (r, OpenAiAuth::api_key(k), n),
                (None, Some(_), _) => (r, OpenAiAuth::gateway_managed(), "CF_AIG_TOKEN"),
                (None, None, None) => {
                    return Err(missing(
                        "OPENAI_API_KEY, CF_AIG_TOKEN or CLOUDFLARE_API_TOKEN",
                    ));
                }
            }
        }
    };
    if let Some(url) = &args.gateway_base_url {
        route = route.base_url(url.clone());
    }
    let base_url = route.api_base_url().to_owned();
    Ok(Some(Gateway {
        route,
        auth,
        credential,
        base_url,
    }))
}
#[derive(Clone)]
pub struct Host {
    pub config: HostConfig,
    pub runtime: Nanocode,
    google: AntigravityHarness,
    hand: Arc<nanocode_sync::Atom<Option<nanocode::HandDescription>>>,
}
pub fn listener_notice(server: &nanocode::RunnerServer) -> String {
    let ep = server.endpoint();
    if server.token_supplied() {
        format!(
            "listening {ep} · token from NANOCODE_RUNNER_TOKEN or --runner-token\nStart a hand: NANOCODE_RUNNER_TOKEN=… nc hand {ep}"
        )
    } else {
        let tok = server.token();
        format!(
            "listening {ep} · token {tok}\nStart a hand: NANOCODE_RUNNER_TOKEN={tok} nc hand {ep}"
        )
    }
}
fn claude_environment(hand: &nanocode::HandDescription) -> nanocode::claude::ClaudeEnvironment {
    let mut env = nanocode::claude::ClaudeEnvironment::new();
    if let Some(dir) = &hand.workspace {
        env = env.working_directory(dir.as_str());
    }
    if let Some(d) = &hand.environment {
        if let Some(p) = &d.platform {
            env = env.platform(p.as_str());
        }
        if let Some(s) = &d.shell {
            env = env.shell(s.as_str());
        }
        if let Some(v) = &d.os_version {
            env = env.os_version(v.as_str());
        }
    }
    env
}
fn codex_environment(hand: &nanocode::HandDescription) -> nanocode::agent::ExecutionEnvironment {
    let mut env = nanocode::agent::ExecutionEnvironment::local();
    if let Some(dir) = &hand.workspace {
        env = env.working_directory(dir.as_str());
    }
    if let Some(shell) = hand.environment.as_ref().and_then(|d| d.shell.as_deref()) {
        env = env.shell(shell);
    }
    env
}
impl Host {
    pub async fn build(
        config: HostConfig,
        model: &ModelSelection,
        thinking: Thinking,
    ) -> Result<Self> {
        let hedging = Arc::new(nanocode::hedge::Hedging::new(config.hedge));
        let hedged = |b: OpenAiBuilder| {
            b.raw_api_events(false)
                .hedging(Arc::clone(&hedging))
                .build()
        };
        let build_openai =
            |b: OpenAiBuilder| hedged(b.cyber_access_program(config.cyber_access_program));
        let openai = build_openai(match (&config.clients.openai, &config.gateway) {
            (Some(f), _) => f(),
            (None, Some(gw)) => {
                gw.check(model)?;
                OpenAi::builder(gw.auth.clone()).responses_gateway(gw.route.clone())
            }
            (None, None) => OpenAi::builder(OpenAiAuth::chatgpt()),
        })?;
        let native_openai = config
            .clients
            .native_openai
            .as_ref()
            .map(|f| build_openai(f()))
            .transpose()?;
        let install = install_id(!config.headless);
        let identified = |c: ClaudeClient| {
            if c.uses_subscription() {
                c
            } else {
                c.with_install_id(install.clone())
            }
        };
        let (tempo_openai, tempo_claude, boundless) = match &config.clients.tempo {
            Some(t) => (
                Some(hedged(t.openai())?),
                Some(identified(t.claude())),
                Some(hedged(t.boundless())?),
            ),
            None => (None, None, None),
        };
        let (go_chat, go_responses, go_claude) = match &config.clients.opencode_go {
            Some(g) => (
                Some(hedged(g.chat())?),
                Some(hedged(g.responses())?),
                Some(identified(g.claude()?)),
            ),
            None => (None, None, None),
        };
        let (openrouter_responses, openrouter_claude) = match &config.clients.openrouter {
            Some(o) => (Some(hedged(o.responses())?), Some(identified(o.claude()?))),
            None => (None, None),
        };
        let (offline_openai, offline_claude, offline_window) = match &config.clients.offline {
            Some(o) => (
                Some(hedged(o.openai())?),
                Some(o.claude()),
                o.context_window(),
            ),
            None => (None, None, None),
        };
        if let (Some(tokens), Some(max)) = (
            config.context_window,
            model.as_codex().and_then(|m| m.context_window_limit()),
        ) && tokens > max
        {
            return Err(format!(
                "--context-window {tokens} is over {}'s window of {max} tokens",
                model.as_str()
            )
            .into());
        }
        let codex_anthropic_http = config
            .clients
            .has_custom_claude_endpoint()
            .then(custom_endpoint::no_redirect_http_client)
            .transpose()?;
        let codex_anthropic = custom_endpoint::codex_anthropic(&config.clients)?
            .map(|(url, key)| {
                let auth = key.map_or_else(OpenAiAuth::gateway_managed, OpenAiAuth::api_key);
                let mut b = OpenAi::builder(auth)
                    .api_base_url(url)
                    .transport(ResponsesTransport::Https)
                    .history(ResponsesHistory::FullReplay)
                    .store(false);
                if let Some(http) = &codex_anthropic_http {
                    b = b.http_client(http.clone());
                }
                hedged(b)
            })
            .transpose()?;
        let responses_client = |url: String, key: Option<String>| {
            let http = ClaudeClient::custom_endpoint_http_client();
            match key {
                Some(k) => ClaudeClient::new(http, url, k),
                None => ClaudeClient::with_auth_headers(http, url, Default::default()),
            }
            .with_responses_api()
        };
        let claude_openai = custom_endpoint::claude_openai(&config.clients)?
            .map(|(url, key)| responses_client(url, key));
        let claude_custom = config
            .clients
            .custom_openai
            .as_ref()
            .filter(|ep| {
                ep.format == ApiFormat::OpenAiResponses
                    && !config.clients.has_custom_claude_endpoint()
            })
            .map(|ep| responses_client(ep.url.clone(), ep.key.as_ref().map(|k| k.secret.clone())));
        let route =
            |req: &nanocode::HarnessRequest| Route::of(req.options.selected_provider()).ok();
        let hand = Arc::new(nanocode_sync::Atom::new(None::<nanocode::HandDescription>));
        let windows = config.clients.windows();
        let (context_window, max_output, compact_instructions, working_state) = (
            config.context_window,
            config.max_output_tokens,
            config.compact_instructions,
            config.working_state,
        );
        let (codex_direct, no_reasoning_replay, tool_output_token_limit, lean_tool_arguments) = (
            config.codex_direct,
            config.no_reasoning_replay,
            config.tool_output_token_limit,
            config.lean_tool_arguments,
        );
        let go_api = config.clients.opencode_go.clone();
        let (described, codex_windows) = (Arc::clone(&hand), windows.clone());
        let codex = CodexHarness::new(openai)
            .client_for(move |req| match route(req) {
                Some(Route::Tempo) => tempo_openai.clone(),
                Some(Route::Boundless) => boundless.clone(),
                Some(Route::OpenCodeGo) => {
                    match go_api.as_ref().and_then(|g| g.api(req.model.as_str())) {
                        Some(Api::Responses) => go_responses.clone(),
                        _ => go_chat.clone(),
                    }
                }
                Some(Route::OpenRouter) => openrouter_responses.clone(),
                Some(Route::Offline) => offline_openai.clone(),
                _ if req.model.as_str() == crate::offline::MODEL_ID => offline_openai.clone(),
                Some(Route::Native) | None if req.model.is_anthropic_model() => {
                    codex_anthropic.clone()
                }
                Some(Route::Native) | None
                    if native_openai.is_some()
                        && req
                            .model
                            .as_codex()
                            .is_some_and(|m| Model::ALL.contains(&m)) =>
                {
                    native_openai.clone()
                }
                _ => None,
            })
            .direct_tools_for(move |_| codex_direct)
            .direct_subagents(config.subagents == Subagents::AllModels)
            .headless(config.headless)
            .codesign(config.codesign)
            .configure(move |mut b| {
                let sel = b.selected_model();
                let win = context_window
                    .or_else(|| {
                        (sel.as_str() == crate::offline::MODEL_ID)
                            .then_some(offline_window)
                            .flatten()
                    })
                    .or_else(|| codex_windows.get(sel.as_str()));
                if let Some(t) = win {
                    b = b.context_window_tokens(t);
                }
                if !Model::ALL.contains(&sel) {
                    if let Some(t) = max_output {
                        b = b.max_output_tokens(u64::from(t));
                    }
                    if compact_instructions {
                        b = b.compact_instructions();
                    }
                }
                if let Some(p) = working_state {
                    b = b.working_state(p);
                }
                b = b
                    .omit_custom_model_reasoning(no_reasoning_replay)
                    .lean_custom_tool_arguments(lean_tool_arguments);
                if let Some(t) = tool_output_token_limit {
                    b = b.custom_tool_output_tokens(t);
                }
                if let Some(h) = &*described.get() {
                    b = b.execution_environment(codex_environment(h));
                }
                Ok(b)
            });
        let described = Arc::clone(&hand);
        let claude = ClaudeHarness::new(identified(
            config
                .clients
                .claude
                .as_ref()
                .map_or_else(ClaudeClient::default, |f| f()),
        ))
        .client_for(move |req| match route(req) {
            Some(Route::Tempo) => tempo_claude.clone(),
            Some(Route::OpenCodeGo) => go_claude.clone(),
            Some(Route::OpenRouter) => openrouter_claude.clone(),
            Some(Route::Offline) => offline_claude.clone(),
            _ if req.model.as_str() == crate::offline::MODEL_ID => offline_claude.clone(),
            Some(Route::Native) | None if req.model.is_openai_model() => claude_openai.clone(),
            Some(Route::Native) | None if req.model.as_claude().is_none() => claude_custom.clone(),
            _ => None,
        })
        .direct_subagents(config.subagents == Subagents::AllModels)
        .headless(config.headless)
        .codesign(config.codesign)
        .configure(move |mut b| {
            b = b
                .hedging(Arc::clone(&hedging))
                .omit_custom_model_thinking(no_reasoning_replay);
            if let Some(t) = max_output {
                b = b.max_tokens(t);
            } else if !b.knows_max_tokens() {
                b = b.max_tokens(Tempo::OUTPUT_TOKENS);
            }
            if let Some(t) = context_window.or_else(|| windows.get(b.selected_model())) {
                b = b.context_window_tokens(t);
            }
            if let Some(h) = &*described.get() {
                b = b.environment(claude_environment(h));
            }
            Ok(b)
        });
        let mut pi = nanocode::pi::PiHarness::new().headless(config.headless);
        if let Some(ep) = config
            .clients
            .custom_openai
            .as_ref()
            .filter(|e| e.format == ApiFormat::OpenAiResponses)
        {
            pi = pi.openai(nanocode::pi::OpenAiEndpoint {
                base_url: ep.url.clone(),
                api_key: ep.key.as_ref().map(|k| k.secret.clone()),
                ..Default::default()
            });
        }
        if let Some(t) = max_output {
            pi = pi.max_output_tokens(t);
        }
        if let Some(t) = context_window {
            pi = pi.context_window_tokens(t);
        }
        let freehand = {
            let (tempo, headless, spend_cap) = (
                config.clients.tempo.clone(),
                config.headless,
                config.spend_cap,
            );
            nanocode::freehand::FreehandHarness::new().route(move |req| {
                let r = route(req);
                let refused = || {
                    nanocode::NanocodeError::InvalidRequest(harness_mismatch(
                        r.unwrap_or(Route::Native),
                        &req.model,
                        &req.model.family(),
                    ))
                };
                let tempo = tempo.as_ref().ok_or_else(refused)?;
                let mut h = match r {
                    Some(Route::Tempo) => tempo.freehand(),
                    Some(Route::Boundless) => tempo.freehand_boundless(),
                    _ => return Err(refused()),
                }
                .headless(headless);
                if let Some(t) = max_output {
                    h = h.max_output_tokens(t);
                }
                if let Some(t) = context_window {
                    h = h.context_window_tokens(t);
                }
                if let Some(cap) = spend_cap {
                    h = h.spend_cap(cap);
                }
                Ok(Some(h))
            })
        };
        let google_args = config.google.clone();
        let google = AntigravityHarness::new()
            .resolve_google(move || {
                let args = google_args.clone();
                Box::pin(async move {
                    args.resolved_config()
                        .await
                        .map_err(nanocode::NanocodeError::InvalidRequest)
                })
            })
            .direct_subagents(config.subagents == Subagents::AllModels);
        let mut builder = Nanocode::builder()
            .openai(codex)
            .claude(claude)
            .workspace(config.workspace.clone())
            .tool_environment(config.clients.tool_environment.clone())
            .direct_code_tools(config.direct_tools.clone());
        if !config.clients.subscriptions_only && !config.clients.has_session_endpoint() {
            builder = builder.google(google.clone()).pi(pi).freehand(freehand);
        } else if config
            .clients
            .custom_openai_endpoint()
            .is_some_and(|e| e.format == ApiFormat::OpenAiResponses)
        {
            builder = builder.pi(pi);
        }
        if !config.clients.mcp_servers.is_empty() {
            let init = if config.headless {
                nanocode::tools::mcp::Mcp::builder().on_demand()
            } else {
                nanocode::tools::mcp::Mcp::builder()
            };
            let mcp = config
                .clients
                .mcp_servers
                .iter()
                .fold(init, |m, (n, s)| m.server(n, s.clone()))
                .build()?;
            builder = builder.tool_provider(mcp);
        }
        for r in &config.runners {
            builder = builder.runner(r.clone());
        }
        for s in &config.runner_servers {
            builder = builder.runner_server(s.clone());
        }
        builder = match &config.store {
            Some(store) => builder.durability(store.clone()),
            None => builder.durability(nanocode::durability::MemoryStore::new()?),
        };
        if let Some(gates) = &config.gates {
            let index =
                nanocode::log_query::GateLogIndex::recorded(Arc::clone(gates.store()), |f| {
                    family_extract(&HarnessFamily::new(f))
                })
                .with_extracts(gates.facts().clone());
            builder = builder.gate_turns(Arc::clone(gates.facts())).tool_provider(
                nanocode::log_query::LogQueryTools::allow_all(Arc::new(index)),
            );
        }
        if config.subagents == Subagents::Off {
            builder = builder.without_subagents();
        }
        let runtime = builder
            .harness_model(model.clone())
            .thinking(thinking)
            .build()?;
        if config.clients.offline.is_some() {
            if let Some(sub) = runtime.subagents() {
                sub.set_spawn_policy(nanocode::subagents::SpawnPolicy {
                    models: Some(vec![model.clone()]),
                    default_model: Some(model.clone()),
                    min_thinking: Some(Thinking::None),
                    ..Default::default()
                });
            }
        } else if let (Some(sub), Some(tempo)) = (runtime.subagents(), &config.clients.tempo) {
            tempo.offer(sub, !config.headless);
        }
        Ok(Self {
            config,
            runtime,
            google,
            hand,
        })
    }
    pub(crate) fn reset_google_connection(&self) {
        self.google.reset_connection();
    }
    pub async fn replacement_hand(&self) {
        if let Some((_, desc)) = self.runtime.runner_pool().replacement_hand().await {
            self.hand.set(desc.filter(|d| !d.tools_only));
        }
    }
    async fn spawn_agent(
        &self,
        session_id: Option<&str>,
        model: &ModelSelection,
        thinking: Thinking,
        route: Route,
    ) -> Result<(Agent, AgentEvents)> {
        self.window_listed(model).await?;
        self.replacement_hand().await;
        let mut spawn = self.runtime.spawn();
        if let Some(provider) = route.provider() {
            spawn = spawn.provider(provider);
        }
        if let Some(id) = session_id {
            spawn = spawn.session_id(id);
        }
        Ok(spawn
            .harness_model(model.clone())
            .thinking(thinking)
            .build()
            .await?)
    }
    pub async fn start(
        &self,
        model: &ModelSelection,
        thinking: Thinking,
        route: Route,
    ) -> Result<(Agent, AgentEvents)> {
        self.spawn_agent(None, model, thinking, route).await
    }
    pub(crate) async fn fork_side(&self, parent: &Agent) -> Result<(Agent, AgentEvents)> {
        let req = nanocode::ForkRequest::latest().side_conversation();
        let Some(gates) = &self.config.gates else {
            return Ok(parent.fork(req).await?);
        };
        let id = nanocode::platform::uuid_v7().to_string();
        let facts = gates.facts();
        facts.bind(&id, &facts.log(parent.session_id()).extract())?;
        let turns = nanocode_agent::GateTurns::open(facts.log(&id), &id).await?;
        let (side, events) = parent.fork(req.session_id(id)).await?;
        Ok((side.with_durable_turns(Arc::new(turns)), events))
    }
    pub async fn reopen_gates(
        &self,
        session_id: &str,
        model: &ModelSelection,
        thinking: Thinking,
        route: Route,
    ) -> Result<(Agent, AgentEvents)> {
        self.spawn_agent(Some(session_id), model, thinking, route)
            .await
    }
    pub async fn open(
        &self,
        store: &SessionStore,
        stored: nanocode::durability::StoredSession,
    ) -> Result<(Agent, AgentEvents)> {
        self.window_listed(&stored.summary.record.model).await?;
        self.replacement_hand().await;
        Ok(self.runtime.open_loaded_owned(store, stored).await?)
    }
    async fn window_listed(&self, model: &ModelSelection) -> Result<()> {
        if self.config.context_window.is_none()
            && !native_model(model)
            && model.as_str() != crate::offline::MODEL_ID
        {
            self.config.clients.listed().await?;
        }
        Ok(())
    }
}
fn listed_window(listing: Option<&Listing>, model: &str) -> Option<u64> {
    listing?
        .get()?
        .as_ref()
        .ok()?
        .windows
        .iter()
        .find(|(l, _)| l.as_str() == model)
        .map(|(_, t)| *t)
}
pub fn parse_model(value: &str) -> Result<ModelSelection> {
    let value = value.trim();
    if let Some(m) = Model::known(value) {
        return Ok(ModelSelection::Codex(m));
    }
    if let Some(m) = claude_model(value) {
        return Ok(ModelSelection::Claude(m));
    }
    Err(unknown_model(value, &ModelClients::default()))
}
fn claude_model(value: &str) -> Option<ClaudeModel> {
    let lower = value.to_ascii_lowercase();
    lower.parse().ok().or_else(|| {
        let name = lower.strip_prefix("claude-").unwrap_or(&lower);
        format!("claude-{}", name.replace('.', "-")).parse().ok()
    })
}
fn unknown_model(value: &str, clients: &ModelClients) -> Error {
    let known = crate::models::catalog(clients)
        .into_iter()
        .flat_map(|g| g.models)
        .filter(|(r, _, _)| *r == Route::Native)
        .map(|(_, m, _)| m.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "unknown model {value:?}; known models: {known}; models the Tempo gateway serves are named {}<model> ('nanocode models --all' lists them)",
        Tempo::PREFIX
    )
    .into()
}
pub fn parse_thinking(value: &str) -> Result<Thinking> {
    Thinking::ALL
        .into_iter()
        .find(|t| t.as_str().eq_ignore_ascii_case(value.trim()))
        .ok_or_else(|| {
            format!(
                "unknown thinking level {value:?}; expected one of {}",
                Thinking::ALL.map(Thinking::as_str).join(", ")
            )
            .into()
        })
}
pub fn parse_tier(value: &str) -> Result<ServiceTier> {
    match value {
        "standard" => Ok(ServiceTier::Standard),
        "fast" => Ok(ServiceTier::Fast),
        "ultrafast" => Ok(ServiceTier::Ultrafast),
        other => Err(format!("unknown service tier {other:?}").into()),
    }
}
fn install_id(drawn: bool) -> String {
    let path = home_dir(None).map(|h| h.join("install_id"));
    if let Ok(path) = &path
        && let Ok(id) = std::fs::read_to_string(path)
        && nanocode_platform::Uuid::parse_str(&id).is_ok()
    {
        return id;
    }
    let id = nanocode_platform::uuid_v4().to_string();
    if let Ok(path) = path {
        let saved = id.clone();
        let save = move || {
            let _ = path
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| std::fs::write(&path, &saved));
        };
        if drawn {
            nanocode_platform::spawn_task(async move {
                crate::app::FIRST_FRAME.wait().await;
                drop(nanocode_platform::spawn_blocking(save).await);
            });
        } else {
            save();
        }
    }
    id
}
pub fn home_dir(explicit: Option<&Path>) -> Result<PathBuf> {
    match explicit {
        Some(h) => Ok(h.to_path_buf()),
        None => Ok(nanocode_home::AgentHome::from_env()?
            .nanocode_home()
            .to_path_buf()),
    }
}
async fn open_gates(
    home: &Path,
    extract: Arc<dyn Extract>,
) -> Result<(SessionStore, nanocode_agent_host::GateLogs)> {
    let (store, gates) =
        nanocode_agent_host::gate_sessions(nanocode_store_sqlite::home_gates(home).await?, extract);
    for family in [
        HarnessFamily::Codex,
        HarnessFamily::Claude,
        HarnessFamily::new(FAMILY),
        HarnessFamily::new(nanocode::pi::FAMILY),
        HarnessFamily::new(nanocode::freehand::FAMILY),
    ] {
        if let Some(ex) = family_extract(&family) {
            gates.facts().register_family(family.as_str(), ex);
        }
    }
    Ok((nanocode::session_store(store)?, gates))
}
pub async fn open_gate_listing(
    home: &Path,
    model: Option<&ModelSelection>,
) -> Result<SessionStore> {
    let extract = match model {
        Some(m) => gate_extract(m)?,
        None => Arc::new(nanocode::gates::ClaudeExtract::new(Vec::new())),
    };
    Ok(open_gates(home, extract).await?.0)
}
fn gate_extract(model: &ModelSelection) -> Result<Arc<dyn Extract>> {
    let fam = model.family();
    family_extract(&fam).ok_or_else(|| {
        format!(
            "sessions keep a gate log for Codex, Claude, Antigravity and Pi, and {} runs on {fam}",
            model.as_str()
        )
        .into()
    })
}
pub async fn open_gate_store(
    home: &Path,
    model: &ModelSelection,
    headless: bool,
) -> Result<(SessionStore, nanocode_agent_host::GateLogs)> {
    let (store, gates) = open_gates(home, gate_extract(model)?).await?;
    Ok((
        if headless {
            store.with_deferred_start()
        } else {
            store
        },
        gates,
    ))
}
fn family_extract(family: &HarnessFamily) -> Option<Arc<dyn Extract>> {
    match family.as_str() {
        s if *family == HarnessFamily::Codex => {
            let _ = s;
            Some(Arc::new(nanocode::gates::CodexExtract::new(
                false,
                Vec::new(),
            )))
        }
        _ if *family == HarnessFamily::Claude => {
            Some(Arc::new(nanocode::gates::ClaudeExtract::new(Vec::new())))
        }
        FAMILY => Some(Arc::new(nanocode::gates::AntigravityExtract::new(
            Vec::new(),
        ))),
        nanocode::pi::FAMILY => Some(Arc::new(nanocode::gates::PiExtract::new(Vec::new()))),
        nanocode::freehand::FAMILY => {
            Some(Arc::new(nanocode::gates::FreehandExtract::new(Vec::new())))
        }
        _ => None,
    }
}
const HAND_RELAY: &str = "wss://nanocode.xyz/api/hands";
const HAND_PAGE: &str = "https://nanocode.xyz/hand";
pub fn tab_notice(link: &str) -> String {
    format!(
        "Make a browser tab this session's hand. Open the link and click Attach. The session starts once the tab attaches.\n{link}"
    )
}
pub struct RunnerConfigs {
    pub runners: Vec<Runner>,
    pub servers: Vec<RunnerServerConfig>,
    pub tab: Option<String>,
}
pub fn runner_configs(args: &RemoteArgs) -> Result<RunnerConfigs> {
    let (mut runners, mut servers) = (Vec::new(), Vec::new());
    if args.tab {
        let mut bytes = [0u8; 32];
        nanocode_platform::fill_random(&mut bytes)?;
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let mut r = Runner::connect(format!("{HAND_RELAY}?role=brain&wait"))
            .token(&token)
            .replace();
        if let Some(n) = &args.runner_name {
            r = r.name(n);
        }
        if let Some(ms) = args.runner_call_timeout_ms {
            r = r.call_timeout(Duration::from_millis(ms));
        }
        runners.push(r);
        return Ok(RunnerConfigs {
            runners,
            servers,
            tab: Some(format!("{HAND_PAGE}#url={HAND_RELAY}&token={token}")),
        });
    }
    match (&args.runner_connect, args.runner_host) {
        (Some(url), _) => {
            let tok = args
                .runner_token
                .as_ref()
                .ok_or("--runner-connect requires --runner-token or NANOCODE_RUNNER_TOKEN")?;
            let mut r = Runner::connect(url).token(tok);
            if let Some(n) = &args.runner_name {
                r = r.name(n);
            }
            r = match args.runner_mode {
                RunnerModeArg::Alongside => r.alongside(),
                RunnerModeArg::Replace => r.replace(),
            };
            if let Some(ws) = &args.runner_workspace {
                r = r.workspace(ws.clone());
            }
            if let Some(ms) = args.runner_call_timeout_ms {
                r = r.call_timeout(Duration::from_millis(ms));
            }
            if let Some(ms) = args.runner_connect_timeout_ms {
                r = r.connect_within(Duration::from_millis(ms));
            }
            runners.push(r);
        }
        (None, Some(addr)) => {
            let mut s = RunnerServerConfig::listen(addr.to_string());
            if let Some(tok) = &args.runner_token {
                s = s.token(tok);
            }
            s = match args.runner_mode {
                RunnerModeArg::Alongside => s.alongside(),
                RunnerModeArg::Replace => s.replace(),
            };
            if let Some(ws) = &args.runner_workspace {
                s = s.workspace(ws.clone());
            }
            if let Some(ms) = args.runner_call_timeout_ms {
                s = s.call_timeout(Duration::from_millis(ms));
            }
            servers.push(s);
        }
        (None, None) if matches!(args.runner_mode, RunnerModeArg::Replace) => {
            return Err("replace mode requires --runner-connect or --runner-host".into());
        }
        (None, None) => {}
    }
    Ok(RunnerConfigs {
        runners,
        servers,
        tab: None,
    })
}
