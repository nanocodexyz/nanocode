use crate::oauth::{bearer_header, collect_body, jptr, jstr, ju64, present, redact};
use crate::plan::{self, PLAN_LOGIN_COMMAND, PlanAuth};
use crate::project::{Projects, Saved, Store};
use crate::sim::{Mutation, mutated};
use crate::subscription::{SearchModelError, SubscriptionAuth};
use crate::wire::{ContentsBody, GenerateResponse, Part, Reply, SseDecoder, merge_parts};
use nanocode_google_auth::GoogleAuth;
use nanocode_http::Method;
use nanocode_http::header::{HeaderMap, HeaderName, HeaderValue};
use nanocode_http::layer::{Body, Request, RequestBody, Sender};
use nanocode_sync::StreamExt;
use serde_json::Value;
use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const GATEWAY_TIER: &str = "CiphbnRpZ3Jhdml0eS5jbGlfZ2F0ZXdheS5lbnZfcHJvZC50aWVyX3BhaWQ=";
const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com";
const VERTEX_GLOBAL_BASE_URL: &str = "https://aiplatform.googleapis.com";
pub const VERTEX_GLOBAL_LOCATION: &str = "global";
pub const SETUP_COMMAND: &str = "nanocode setup google";
pub const ADC_LOGIN_COMMAND: &str = "gcloud auth application-default login";
const SERVICE_DISABLED_BACKOFF: [Duration; 2] = [Duration::from_secs(5), Duration::from_secs(15)];
pub const SUBSCRIPTION_LOGIN_COMMAND: &str = "nanocode login google";
pub const SUBSCRIPTION_BASE_URL: &str = "https://daily-cloudcode-pa.googleapis.com";
pub const USER_AGENT_SUBSCRIPTION: &str = "antigravity/cli/1.5.30 (aidev_client; os_type=linux; arch=amd64; cl=1042669935; auth_method=consumer)";
pub const PLAN_USER_AGENT: &str = concat!("nanocode/", env!("CARGO_PKG_VERSION"));

#[derive(Clone, PartialEq, Eq)]
pub enum Auth {
    ApiKey(String),
    Bearer(String),
    Google(GoogleAuth),
    Subscription(SubscriptionAuth),
    Plan(PlanAuth),
    None,
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ApiKey(_) => "Auth::ApiKey([REDACTED])",
            Self::Bearer(_) => "Auth::Bearer([REDACTED])",
            Self::Google(_) => "Auth::Google([REDACTED])",
            Self::Subscription(_) => "Auth::Subscription([REDACTED])",
            Self::Plan(_) => "Auth::Plan([REDACTED])",
            Self::None => "Auth::None",
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    GeminiApi,
    Gateway,
    Vertex { project: String, location: String },
    VertexExpress,
    Antigravity { project: String },
    GoogleAiPlan,
}

impl Route {
    pub const fn is_vertex(&self) -> bool {
        matches!(self, Self::Vertex { .. } | Self::VertexExpress)
    }

    pub const fn method(&self) -> AuthMethod {
        match self {
            Self::GeminiApi => AuthMethod::ApiKey,
            Self::Gateway => AuthMethod::Gateway,
            Self::Vertex { .. } => AuthMethod::Vertex,
            Self::VertexExpress => AuthMethod::VertexExpress,
            Self::Antigravity { .. } => AuthMethod::Antigravity,
            Self::GoogleAiPlan => AuthMethod::GoogleAiPlan,
        }
    }

    pub const fn user_agent(&self) -> &'static str {
        match self {
            Self::GeminiApi => {
                "antigravity/cli/1.5.30 (aidev_client; os_type=linux; arch=amd64; cl=1042669935; auth_method=api_key)"
            }
            Self::Gateway => {
                "antigravity/cli/1.5.30 (aidev_client; os_type=linux; arch=amd64; cl=1042669935; auth_method=gateway)"
            }
            Self::Vertex { .. } => {
                "antigravity/cli/1.5.30 (aidev_client; os_type=linux; arch=amd64; cl=1042669935; auth_method=vertex_ai)"
            }
            Self::VertexExpress => {
                "antigravity/cli/1.5.30 (aidev_client; os_type=linux; arch=amd64; cl=1042669935; auth_method=vertex_express)"
            }
            Self::Antigravity { .. } => USER_AGENT_SUBSCRIPTION,
            Self::GoogleAiPlan => PLAN_USER_AGENT,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthMethod {
    ApiKey,
    Vertex,
    VertexExpress,
    Gateway,
    Antigravity,
    GoogleAiPlan,
}

impl AuthMethod {
    pub const ALL: [Self; 6] = [
        Self::ApiKey,
        Self::Vertex,
        Self::VertexExpress,
        Self::Gateway,
        Self::Antigravity,
        Self::GoogleAiPlan,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::ApiKey => "api-key",
            Self::Vertex => "vertex",
            Self::VertexExpress => "vertex-express",
            Self::Gateway => "gateway",
            Self::Antigravity => "antigravity",
            Self::GoogleAiPlan => "google-ai-plan",
        }
    }

    pub fn parse(name: &str) -> Result<Option<Self>, String> {
        let name = name.trim().to_ascii_lowercase().replace('_', "-");
        if name.is_empty() || name == "auto" {
            return Ok(None);
        }
        Self::ALL.into_iter().find(|m| m.name() == name).map(Some).ok_or_else(|| {
            format!("unknown Google auth method {name:?}; expected auto, api-key, vertex, vertex-express, gateway, antigravity or google-ai-plan")
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GoogleConfig {
    pub method: Option<AuthMethod>,
    pub project: Option<String>,
    pub location: Option<String>,
    pub state: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct Endpoint {
    pub base_url: String,
    pub auth: Auth,
    pub user_agent: String,
    pub route: Route,
    pub notice: Option<String>,
}

#[derive(Clone, Copy, Debug)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub initial: Duration,
    pub multiplier: u32,
    pub service_disabled: &'static [Duration],
}

impl RetryPolicy {
    pub const NONE: Self = Self {
        max_retries: 0,
        initial: Duration::ZERO,
        multiplier: 1,
        service_disabled: &[],
    };
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 4,
            initial: Duration::from_secs(1),
            multiplier: 2,
            service_disabled: &SERVICE_DISABLED_BACKOFF,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    ServiceDisabled,
    BillingDisabled,
    PermissionDenied,
    ModelNotFound,
    FreeTier,
    RateLimited,
    Reauth,
    Other,
}

fn mentions_reauth(text: &str) -> bool {
    let l = text.to_ascii_lowercase();
    ["invalid_grant", "invalid_rapt", "reauth"]
        .iter()
        .any(|n| l.contains(n))
}

pub fn classify(status: u16, body: &str) -> Failure {
    let val = serde_json::from_str::<Value>(body).ok();
    let reason = val
        .as_ref()
        .and_then(|v| v.pointer("/error/details"))
        .and_then(Value::as_array)
        .and_then(|ds| ds.iter().find_map(|d| jstr(d, "reason")));
    let l = body.to_ascii_lowercase();
    match (status, reason) {
        (_, Some("SERVICE_DISABLED")) => Failure::ServiceDisabled,
        (_, Some("BILLING_DISABLED")) => Failure::BillingDisabled,
        _ if l.contains("free_tier") || l.contains("free tier") => Failure::FreeTier,
        (403, _) if l.contains("has not been used in project") || l.contains("it is disabled") => {
            Failure::ServiceDisabled
        }
        (403, _) if l.contains("billing") => Failure::BillingDisabled,
        (403, _) => Failure::PermissionDenied,
        (404, _) => Failure::ModelNotFound,
        (429, _) => Failure::RateLimited,
        (400 | 401, _) if mentions_reauth(body) => Failure::Reauth,
        _ => Failure::Other,
    }
}

pub fn error_message(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| jptr(&v, "/error/message").map(str::to_owned))
        .unwrap_or_else(|| body.trim().to_owned())
}

#[derive(Debug)]
pub enum ClientError {
    Transport(String),
    Interrupted(String),
    Status {
        status: u16,
        body: String,
        hint: Option<String>,
    },
    Decode(String),
    InvalidRequest(String),
    Blocked(String),
    Auth(String),
    SubscriptionAuth(String),
    PlanAuth(String),
}

impl ClientError {
    pub fn retryable(&self) -> bool {
        match self {
            Self::Transport(_) => true,
            Self::Status { status, body, .. } => {
                classify(*status, body) != Failure::FreeTier
                    && matches!(status, 408 | 429 | 500 | 502 | 503 | 504)
            }
            _ => false,
        }
    }

    pub fn is_context_overflow(&self) -> bool {
        let Self::Status {
            status: 400, body, ..
        } = self
        else {
            return false;
        };
        let l = body.to_ascii_lowercase();
        (l.contains("input token count") && l.contains("exceed"))
            || [
                "exceeds the maximum number of tokens",
                "prompt is too long",
                "context_length_exceeded",
                "maximum context length",
                "exceeds the context window",
                "exceed context limit",
            ]
            .iter()
            .any(|p| l.contains(p))
    }

    pub fn failure(&self) -> Failure {
        match self {
            Self::Status { status, body, .. } => classify(*status, body),
            Self::Auth(d) | Self::SubscriptionAuth(d) | Self::PlanAuth(d) if mentions_reauth(d) => {
                Failure::Reauth
            }
            _ => Failure::Other,
        }
    }
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(d) => write!(f, "Gemini transport error: {d}"),
            Self::Interrupted(d) => write!(f, "the host stopped the Gemini request: {d}"),
            Self::Status { status, body, hint } => {
                write!(f, "Gemini API returned {status}: {}", error_message(body))?;
                if let Some(h) = hint {
                    write!(f, "\nhint: {h}")?;
                }
                Ok(())
            }
            Self::Decode(d) => write!(f, "Gemini response could not be decoded: {d}"),
            Self::InvalidRequest(d) => write!(f, "Gemini request is invalid: {d}"),
            Self::Blocked(d) => write!(f, "Gemini blocked the request: {d}"),
            Self::SubscriptionAuth(d) => {
                write!(f, "Antigravity subscription authentication failed: {d}")?;
                if mentions_reauth(d) {
                    write!(
                        f,
                        "\nhint: run `{SUBSCRIPTION_LOGIN_COMMAND}` to sign in again"
                    )?;
                }
                Ok(())
            }
            Self::PlanAuth(d) => write!(f, "Google AI plan authentication failed: {d}"),
            Self::Auth(d) => {
                write!(f, "Google authentication failed: {d}")?;
                if mentions_reauth(d) {
                    write!(
                        f,
                        "\nhint: your Google sign-in expired or needs reauthentication: run `{ADC_LOGIN_COMMAND}`"
                    )?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for ClientError {}

pub fn vertex_base_url(location: &str) -> String {
    match location {
        VERTEX_GLOBAL_LOCATION => VERTEX_GLOBAL_BASE_URL.to_owned(),
        "us" => "https://aiplatform.us.rep.googleapis.com".to_owned(),
        "eu" => "https://aiplatform.eu.rep.googleapis.com".to_owned(),
        loc => format!("https://{loc}-aiplatform.googleapis.com"),
    }
}

fn put_hdr(headers: &mut HeaderMap, name: &'static str, value: &str, sensitive: bool) {
    if let Ok(mut hv) = HeaderValue::from_str(value) {
        if sensitive {
            hv.set_sensitive(true);
        }
        headers.insert(HeaderName::from_static(name), hv);
    }
}

impl Endpoint {
    fn make(base: &str, auth: Auth, route: Route) -> Self {
        Self {
            base_url: base.trim_end_matches('/').to_owned(),
            auth,
            user_agent: route.user_agent().to_owned(),
            route,
            notice: None,
        }
    }

    pub fn from_env(lookup: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let get = |n: &str| present(lookup(n));
        Self::gateway(&get).or_else(|| Self::api_key(&get))
    }

    fn gateway(get: &dyn Fn(&str) -> Option<String>) -> Option<Self> {
        let auth = get("AGY_LLM_GATEWAY_API_KEY").map_or(Auth::None, Auth::Bearer);
        Some(Self::make(
            &get("AGY_LLM_GATEWAY_URL")?,
            auth,
            Route::Gateway,
        ))
    }

    fn api_key(get: &dyn Fn(&str) -> Option<String>) -> Option<Self> {
        let key = get("GEMINI_API_KEY").or_else(|| get("GOOGLE_API_KEY"))?;
        let base = get("GEMINI_BASE_URL").or_else(|| get("GOOGLE_GEMINI_BASE_URL"));
        Some(Self::make(
            base.as_deref().unwrap_or(DEFAULT_BASE_URL),
            Auth::ApiKey(key),
            Route::GeminiApi,
        ))
    }

    fn vertex_express(get: &dyn Fn(&str) -> Option<String>) -> Option<Self> {
        let key = get("GOOGLE_API_KEY").or_else(|| get("GEMINI_API_KEY"))?;
        let base = get("GOOGLE_VERTEX_BASE_URL");
        Some(Self::make(
            base.as_deref().unwrap_or(VERTEX_GLOBAL_BASE_URL),
            Auth::ApiKey(key),
            Route::VertexExpress,
        ))
    }

    pub fn for_subscription(auth: &SubscriptionAuth, base: Option<&str>) -> Self {
        let route = Route::Antigravity {
            project: auth.project().to_owned(),
        };
        Self::make(
            base.unwrap_or(SUBSCRIPTION_BASE_URL),
            Auth::Subscription(auth.clone()),
            route,
        )
    }

    pub fn for_plan(auth: &PlanAuth, base: Option<&str>) -> Self {
        Self::make(
            base.unwrap_or(DEFAULT_BASE_URL),
            Auth::Plan(auth.clone()),
            Route::GoogleAiPlan,
        )
    }

    pub fn for_vertex(
        auth: &GoogleAuth,
        base: Option<&str>,
        project: &str,
        location: &str,
    ) -> Self {
        let base = base.map_or_else(|| vertex_base_url(location), str::to_owned);
        let auth = Auth::Google(auth.clone().with_user_project(project.to_owned()));
        let route = Route::Vertex {
            project: project.to_owned(),
            location: location.to_owned(),
        };
        Self::make(&base, auth, route)
    }

    async fn vertex(
        config: &GoogleConfig,
        get: &(dyn Fn(&str) -> Option<String> + Sync),
        sender: Arc<dyn Sender>,
        model: &str,
    ) -> Result<Self, String> {
        let auth = GoogleAuth::discover(get, Arc::clone(&sender))
            .await
            .map_err(|e| e.to_string())?;
        let projects = Projects::new(auth.clone(), sender, get);
        let cfg_loc = present(config.location.clone()).or_else(|| get("GOOGLE_CLOUD_LOCATION"));
        let found = auth.project_source(config.project.as_deref(), get);
        if let Some((project, source)) = &found
            && source.is_explicit()
        {
            let loc = cfg_loc.as_deref().unwrap_or(VERTEX_GLOBAL_LOCATION);
            return Ok(projects.endpoint(project, loc));
        }
        let store = Store::locate(config.state.clone(), get);
        let identity = auth.identity();
        if let Some(saved) = store.load(&identity).await {
            let loc = cfg_loc.as_deref().unwrap_or(&saved.location);
            return Ok(projects.endpoint(&saved.project, loc));
        }
        let location = cfg_loc.unwrap_or_else(|| VERTEX_GLOBAL_LOCATION.to_owned());
        let mk_saved = |p: &str| Saved {
            project: p.into(),
            location: location.clone(),
            model: model.into(),
        };
        let mut ruled_out = None;
        if let Some((project, source)) = found {
            let probe = projects.probe(&project, &location, model).await;
            if !probe.rules_out() {
                if probe.is_ready() {
                    let _ = store.save(&identity, mk_saved(&project)).await;
                }
                return Ok(projects.endpoint(&project, &location));
            }
            ruled_out = Some((project, source, probe));
        }
        let skip = ruled_out.as_ref().map(|(p, _, _)| p.as_str());
        let why = match &ruled_out {
            Some((p, s, pr)) => format!("{p} (from {}) answered: {}", s.name(), pr.describe()),
            None => format!(
                "the {} credentials from {} name no project",
                auth.kind().name(),
                auth.origin()
            ),
        };
        let disc = projects.discover(&location, model, skip).await.map_err(|e| {
            format!("Vertex AI needs a Google Cloud project and {why}; listing your projects to find one failed: {e}\nhint: run `{SETUP_COMMAND}`, pass --google-project, or set GOOGLE_CLOUD_PROJECT")
        })?;
        let Some(chosen) = disc.chosen else {
            let fails: Vec<_> = disc
                .probed
                .iter()
                .take(6)
                .map(|(p, pr)| format!("{}: {}", p.id, pr.describe()))
                .collect();
            let more = disc.probed.len().saturating_sub(6);
            let listed = match (fails.is_empty(), more) {
                (true, _) => "you can list no active projects".into(),
                (false, 0) => fails.join("; "),
                (false, n) => format!("{}; and {n} more", fails.join("; ")),
            };
            return Err(format!(
                "Vertex AI needs a Google Cloud project where {model} answers in {location}, and none worked: {why}; {listed}\nhint: run `{SETUP_COMMAND}` to enable Vertex AI (aiplatform.googleapis.com) in one of them, pass --google-project, or use a Gemini API key (GEMINI_API_KEY)"
            ));
        };
        let kept = match store.save(&identity, mk_saved(&chosen.id)).await {
            Ok(p) => format!("saved in {p}"),
            Err(e) => format!("not saved: {e}"),
        };
        let mut ep = projects.endpoint(&chosen.id, &location);
        ep.notice = Some(format!(
            "using Google Cloud project {} for Vertex AI ({why}; {kept}); override with --google-project or GOOGLE_CLOUD_PROJECT, or rerun `{SETUP_COMMAND}`",
            chosen.id
        ));
        Ok(ep)
    }

    pub async fn discover(
        config: &GoogleConfig,
        lookup: &(dyn Fn(&str) -> Option<String> + Sync),
        sender: Arc<dyn Sender>,
        model: &str,
    ) -> Result<Self, String> {
        let get = |n: &str| present(lookup(n));
        let miss = |m: AuthMethod, needs: &str| format!("--google-auth {} needs {needs}", m.name());
        match config.method {
            Some(AuthMethod::Antigravity) => {
                let auth = SubscriptionAuth::discover(&get, sender).await.map_err(|e| {
                    format!("--google-auth antigravity: {e}\nhint: run `{SUBSCRIPTION_LOGIN_COMMAND}`; Application Default Credentials are not Antigravity subscription credentials")
                })?;
                Ok(Self::for_subscription(&auth, None))
            }
            Some(AuthMethod::GoogleAiPlan) => {
                let auth = PlanAuth::discover(&get, sender).await.map_err(|e| {
                    format!("--google-auth google-ai-plan: {e}\nhint: run `{PLAN_LOGIN_COMMAND}`")
                })?;
                Ok(Self::for_plan(&auth, None))
            }
            Some(AuthMethod::Gateway) => {
                Self::gateway(&get).ok_or_else(|| miss(AuthMethod::Gateway, "AGY_LLM_GATEWAY_URL"))
            }
            Some(AuthMethod::ApiKey) => Self::api_key(&get)
                .ok_or_else(|| miss(AuthMethod::ApiKey, "GEMINI_API_KEY or GOOGLE_API_KEY")),
            Some(AuthMethod::VertexExpress) => Self::vertex_express(&get).ok_or_else(|| {
                miss(
                    AuthMethod::VertexExpress,
                    "GOOGLE_API_KEY (a Vertex AI express mode key)",
                )
            }),
            Some(AuthMethod::Vertex) => Self::vertex(config, &get, sender, model)
                .await
                .map_err(|e| format!("--google-auth vertex: {e}")),
            None => {
                if let Some(ep) = Self::gateway(&get) {
                    return Ok(ep);
                }
                let use_v = get("GOOGLE_GENAI_USE_VERTEXAI").is_some_and(|v| {
                    matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes")
                });
                if use_v {
                    let proj =
                        present(config.project.clone()).or_else(|| get("GOOGLE_CLOUD_PROJECT"));
                    if proj.is_none()
                        && let Some(ep) = Self::vertex_express(&get)
                    {
                        return Ok(ep);
                    }
                    return Self::vertex(config, &get, sender, model)
                        .await
                        .map_err(|e| {
                            format!(
                                "GOOGLE_GENAI_USE_VERTEXAI is set but Vertex AI is unavailable: {e}"
                            )
                        });
                }
                if let Some(ep) = Self::api_key(&get) {
                    return Ok(ep);
                }
                Self::vertex(config, &get, sender, model).await.map_err(|e| {
                    format!("the antigravity harness found no Google credentials; tried AGY_LLM_GATEWAY_URL (unset), GOOGLE_GENAI_USE_VERTEXAI (unset), GEMINI_API_KEY and GOOGLE_API_KEY (unset), then Application Default Credentials for Vertex AI: {e}")
                })
            }
        }
    }

    pub fn hint(&self, failure: Failure, model: Option<&str>) -> Option<String> {
        let m = model.unwrap_or("this model");
        match &self.route {
            Route::Antigravity { .. } => return match failure {
                Failure::Reauth => Some(format!("your Antigravity sign-in expired or was rejected: run `{SUBSCRIPTION_LOGIN_COMMAND}`")),
                Failure::PermissionDenied | Failure::ServiceDisabled => Some(format!("this Google account cannot use Antigravity: check its Antigravity access and sign in with `{SUBSCRIPTION_LOGIN_COMMAND}`; Application Default Credentials do not grant subscription access")),
                Failure::BillingDisabled | Failure::FreeTier => Some("check this account's Antigravity subscription eligibility; Cloud project billing and Gemini API keys do not provide Antigravity subscription quota".into()),
                Failure::RateLimited => Some("Antigravity subscription quota is exhausted or rate limited: wait for its reset or check your account's plan; Google Cloud project quota is separate".into()),
                Failure::ModelNotFound => Some(format!("{m} is not available through this Antigravity subscription: check the model name and your account's model access")),
                Failure::Other => None,
            },
            Route::GoogleAiPlan => return match failure {
                Failure::Reauth => Some(format!("your Google AI plan sign-in expired or was rejected: run `{PLAN_LOGIN_COMMAND}`")),
                Failure::PermissionDenied | Failure::ServiceDisabled => Some("Google refused this account or nanocode's OAuth client for the Google AI plan: check that the account has an eligible plan and that the client in the saved sign-in is one Google approved for it".into()),
                Failure::BillingDisabled | Failure::FreeTier => Some("this Google account has no eligible Google AI plan: upgrade it, or use a Gemini API key (GEMINI_API_KEY)".into()),
                Failure::RateLimited => Some("the Google AI plan's quota is used up for now: wait for its reset, or use a Gemini API key".into()),
                Failure::ModelNotFound => Some(format!("{m} is not on the Google AI plan: choose another model")),
                Failure::Other => None,
            },
            _ => {}
        }
        let (project, location) = match &self.route {
            Route::Vertex { project, location } => {
                (Some(project.as_str()), Some(location.as_str()))
            }
            _ => (None, None),
        };
        let elsewhere = format!(
            "run `{SETUP_COMMAND}` to find or set up a project that works, or pass --google-project"
        );
        match (failure, project) {
            (Failure::ServiceDisabled, Some(p)) => Some(format!("Vertex AI (aiplatform.googleapis.com) is not enabled in project {p}: run `{SETUP_COMMAND}`, or enable it with `gcloud services enable aiplatform.googleapis.com --project {p}` (just after enabling, Google can take a few minutes to accept calls)")),
            (Failure::ServiceDisabled, None) => Some("the Gemini API (generativelanguage.googleapis.com) is not enabled for this key's project: enable it in Google AI Studio or the Cloud console".into()),
            (Failure::BillingDisabled, Some(p)) => Some(format!("project {p} has no active billing account: link one in the Cloud console, or {elsewhere}")),
            (Failure::BillingDisabled, None) => Some("this key's project has no active billing account: enable billing in Google AI Studio".into()),
            (Failure::PermissionDenied, Some(p)) => Some(format!("your Google credentials cannot call Vertex AI in project {p} (they need roles/aiplatform.user): {elsewhere}")),
            (Failure::ModelNotFound, Some(_)) if location != Some(VERTEX_GLOBAL_LOCATION) => {
                Some(format!("{m} is not served in {}: try --google-location global", location.unwrap_or_default()))
            }
            (Failure::ModelNotFound, _) => Some(format!("{m} is not available here: check the name with --model")),
            (Failure::FreeTier, None) => Some(format!("{m} needs a paid-tier Gemini API key: enable billing for the key's project in Google AI Studio, or use Vertex AI with `{SETUP_COMMAND}`")),
            (Failure::RateLimited, _) => Some("Gemini kept rate limiting after nanocode's retries: wait a minute and try again, or raise the project's quota".into()),
            (Failure::Reauth, _) => Some(format!("your Google sign-in expired or needs reauthentication: run `{ADC_LOGIN_COMMAND}`")),
            _ => None,
        }
    }

    fn request_hint(&self, status: u16, body: &str, path: &str, hint: Hint<'_>) -> Option<String> {
        let failure = classify(status, body);
        if matches!(self.route, Route::Antigravity { .. } | Route::GoogleAiPlan) {
            let parsed;
            let model = match hint {
                Hint::Model(m) => Some(m),
                Hint::Request(req) => {
                    parsed = serde_json::from_str::<Value>(req).ok();
                    parsed.as_ref().and_then(|v| jstr(v, "model"))
                }
            };
            return self.hint(
                if status == 401 {
                    Failure::Reauth
                } else {
                    failure
                },
                model,
            );
        }
        self.hint(
            failure,
            path.split("/models/")
                .nth(1)
                .and_then(|r| r.split(':').next()),
        )
    }

    pub fn model_path(&self, model: &str, method: &str) -> String {
        match &self.route {
            Route::GeminiApi | Route::Gateway => format!("/v1beta/models/{model}:{method}"),
            Route::Vertex { project, location } => format!(
                "/v1/projects/{project}/locations/{location}/publishers/google/models/{model}:{method}"
            ),
            Route::VertexExpress => format!("/v1/publishers/google/models/{model}:{method}"),
            Route::Antigravity { .. } => format!("/v1internal:{method}"),
            Route::GoogleAiPlan => plan::PLAN_PATH.to_owned(),
        }
    }

    async fn authorized_headers(
        &self,
    ) -> Result<(HeaderMap, Option<String>, Option<String>), ClientError> {
        let mut h = HeaderMap::new();
        put_hdr(&mut h, "user-agent", &self.user_agent, false);
        put_hdr(&mut h, "content-type", "application/json", false);
        put_hdr(&mut h, "accept-encoding", "gzip", false);
        if self.route == Route::Gateway {
            put_hdr(&mut h, "x-goog-ext-525006001-bin", GATEWAY_TIER, false);
        }
        if self.route == Route::GoogleAiPlan {
            put_hdr(&mut h, "accept", "text/event-stream", false);
        }
        let (tok, proj, strict) = match &self.auth {
            Auth::ApiKey(k) => {
                put_hdr(&mut h, "x-goog-api-key", k, false);
                return Ok((h, None, None));
            }
            Auth::Bearer(t) => {
                put_hdr(&mut h, "authorization", &format!("Bearer {t}"), false);
                return Ok((h, None, None));
            }
            Auth::None => return Ok((h, None, None)),
            Auth::Subscription(a) => {
                let r = a
                    .resolve_auth()
                    .await
                    .map_err(ClientError::SubscriptionAuth)?;
                (r.access_token, Some(r.project), true)
            }
            Auth::Plan(a) => (a.token().await.map_err(ClientError::PlanAuth)?, None, true),
            Auth::Google(a) => {
                let t = a
                    .token()
                    .await
                    .map_err(|e| ClientError::Auth(e.to_string()))?;
                if let Some(p) = a.user_project() {
                    put_hdr(&mut h, "x-goog-user-project", p, true);
                }
                (t, None, false)
            }
        };
        if strict {
            let hv = bearer_header(&tok, "invalid access token header")
                .map_err(ClientError::SubscriptionAuth)?;
            h.insert(HeaderName::from_static("authorization"), hv);
        } else {
            put_hdr(&mut h, "authorization", &format!("Bearer {tok}"), true);
        }
        Ok((h, Some(tok), proj))
    }
}

#[non_exhaustive]
pub enum StreamEvent<'a> {
    AttemptStarted {
        attempt: u32,
    },
    ResponseHeaders {
        attempt: u32,
        send_ns: u64,
    },
    Part(&'a Part),
    Retrying {
        attempt: u32,
        next_attempt: u32,
        max_attempts: u64,
        delay: Duration,
        error: &'a ClientError,
        error_class: &'static str,
    },
}

#[derive(Clone)]
pub struct Client {
    endpoint: Endpoint,
    sender: Arc<dyn Sender>,
    retry: RetryPolicy,
    subscription_session: Option<String>,
}

#[derive(Clone, Copy)]
enum GenerateKind {
    Agent,
    WebSearch,
}

enum Payload<'a> {
    Ready(RequestBody),
    Raw {
        model: &'a str,
        body: &'a str,
        kind: GenerateKind,
    },
    Contents {
        model: &'a str,
        body: ContentsBody,
        facts: &'a BodyFacts,
    },
}

#[cfg(not(target_family = "wasm"))]
struct NativeSender(nanocode_http::Client);

#[cfg(not(target_family = "wasm"))]
impl Sender for NativeSender {
    fn send(
        &self,
        request: Request,
    ) -> nanocode_http::layer::BoxFuture<
        '_,
        Result<nanocode_http::layer::Response, nanocode_http::layer::Error>,
    > {
        Box::pin(async move {
            nanocode_http::ClientSender::new(&self.0)
                .send(request)
                .await
        })
    }
}

fn session_identity(id: &str) -> String {
    let h = id.bytes().fold(0xcbf29ce484222325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
    });
    (h as i64).to_string()
}

fn format_request_id(
    cascade: Option<&str>,
    id: Option<&str>,
    step: Option<i32>,
) -> Result<String, ClientError> {
    let Some(id) = id.filter(|s| !s.is_empty()) else {
        return Ok(format!("agent/{}", nanocode_platform::uuid_v4()));
    };
    let step = step.filter(|s| *s >= 0).ok_or_else(|| {
        ClientError::InvalidRequest(
            "Antigravity trajectory labels require a valid last_step_index".into(),
        )
    })?;
    let ms = nanocode_platform::unix_millis();
    Ok(match cascade.filter(|s| !s.is_empty()) {
        Some(c) => format!("agent/{c}/{ms}/{id}/{step}"),
        None => format!("agent/{ms}/{id}/{step}"),
    })
}

fn check_sub_model(model: &str, thinking_level: bool) -> Result<(), ClientError> {
    if !model.starts_with("gemini-") {
        return Err(ClientError::InvalidRequest(format!(
            "the subscription route currently supports Gemini models only, not {model}; choose an exact Gemini model ID available to your Antigravity account"
        )));
    }
    if model.starts_with("gemini-2") && thinking_level {
        return Err(ClientError::InvalidRequest(
            "Gemini 2 models require a numeric thinkingBudget, not thinkingLevel; supply a compatible generationConfig or choose a Gemini 3 or later model".into(),
        ));
    }
    Ok(())
}

fn resolve_neon<'a>(model: &'a str, config: Option<&Value>) -> Result<&'a str, ClientError> {
    if model != "gemini-4-neon" || mutated(Mutation::NeonAliasUnresolved) {
        return Ok(model);
    }
    match config.and_then(|c| c.pointer("/thinkingConfig/thinkingLevel")) {
        None => Ok("gemini-4-neon-high"),
        Some(Value::String(l)) if l.eq_ignore_ascii_case("HIGH") => Ok("gemini-4-neon-high"),
        Some(Value::String(l)) if l.eq_ignore_ascii_case("LOW") => Ok("gemini-4-neon-low"),
        Some(Value::String(l)) if l.eq_ignore_ascii_case("MEDIUM") => Ok("gemini-4-neon-medium"),
        Some(Value::String(l)) if l.eq_ignore_ascii_case("XHIGH") => Ok("gemini-4-neon-xhigh"),
        Some(l) => Err(ClientError::InvalidRequest(format!(
            "Antigravity subscription model gemini-4-neon does not support thinkingLevel {l}; choose LOW, MEDIUM, HIGH or XHIGH"
        ))),
    }
}

impl Client {
    pub fn new(endpoint: Endpoint, sender: Arc<dyn Sender>) -> Self {
        let subscription_session =
            matches!(endpoint.route, Route::Antigravity { .. }).then(|| session_identity(""));
        Self {
            endpoint,
            sender,
            retry: RetryPolicy::default(),
            subscription_session,
        }
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn native_sender() -> Result<Arc<dyn Sender>, ClientError> {
        nanocode_tls::install_default_rustls_crypto_provider();
        let http = nanocode_http::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .read_timeout(Duration::from_secs(600))
            .build()
            .map_err(|e| ClientError::Transport(e.to_string()))?;
        Ok(Arc::new(NativeSender(http)))
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn native(endpoint: Endpoint) -> Result<Self, ClientError> {
        Ok(Self::new(endpoint, Self::native_sender()?))
    }

    pub const fn max_retries(&self) -> u32 {
        self.retry.max_retries
    }
    #[must_use]
    pub const fn with_retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }
    pub const fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }
    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.endpoint.base_url)
    }

    fn with_hint(&self, mut error: ClientError, path: &str, hint: Hint<'_>) -> ClientError {
        if let ClientError::Status {
            status,
            body,
            hint: slot,
        } = &mut error
            && slot.is_none()
        {
            *slot = self.endpoint.request_hint(*status, body, path, hint);
        }
        error
    }

    fn resolve_session(&self, cascade: Option<&str>) -> Result<String, ClientError> {
        if !mutated(Mutation::SubscriptionSessionConstant)
            && let Some(id) = cascade.filter(|s| !s.is_empty())
        {
            return Ok(session_identity(id));
        }
        self.subscription_session
            .clone()
            .ok_or_else(|| ClientError::InvalidRequest("missing subscription session".into()))
    }

    fn is_default_gemini_api(&self) -> bool {
        self.endpoint.route == Route::GeminiApi
            && self.endpoint.base_url.trim_end_matches('/') == DEFAULT_BASE_URL
    }

    fn sub_project<'a>(&'a self, fallback: &'a str, resolved: Option<&'a str>) -> Cow<'a, str> {
        if let Some(p) = resolved {
            return Cow::Borrowed(p);
        }
        match &self.endpoint.auth {
            Auth::Subscription(a) => Cow::Owned(a.current_project()),
            _ => Cow::Borrowed(fallback),
        }
    }

    async fn send_once(
        &self,
        method: Method,
        path: &str,
        payload: &Payload<'_>,
    ) -> Result<nanocode_http::layer::Response, Attempt> {
        let (headers, token, project) = self
            .endpoint
            .authorized_headers()
            .await
            .map_err(Attempt::Fatal)?;
        let body = match payload {
            Payload::Ready(b) => Ok(b.clone()),
            Payload::Raw { model, body, kind } => self
                .request_body(model, body, *kind, project.as_deref())
                .map(|b| RequestBody::from(b.into_owned())),
            Payload::Contents { model, body, facts } => {
                self.contents_body(model, body.clone(), facts, project.as_deref())
            }
        }
        .map_err(Attempt::Fatal)?;
        let resp = self
            .sender
            .send(Request {
                method,
                url: self.url(path),
                headers,
                body,
            })
            .await
            .map_err(|e| Attempt::transport(&e, true))?;
        let status = resp.status.as_u16();
        if resp.status.is_success() {
            return Ok(resp);
        }
        let refreshed = status == 401
            && token.as_deref().is_some_and(|t| match &self.endpoint.auth {
                Auth::Google(a) => {
                    a.invalidate(t);
                    true
                }
                Auth::Subscription(a) => {
                    a.invalidate(t);
                    true
                }
                Auth::Plan(a) => {
                    a.invalidate(t);
                    true
                }
                _ => false,
            });
        let raw = collect_body(resp.body).await.unwrap_or_default();
        let static_sec = match &self.endpoint.auth {
            Auth::ApiKey(k) | Auth::Bearer(k) => Some(k.as_str()),
            _ => None,
        };
        let secrets: Vec<&str> = token.as_deref().into_iter().chain(static_sec).collect();
        let body = redact(&String::from_utf8_lossy(&raw), &secrets);
        let failure = classify(status, &body);
        let lower = body.to_ascii_lowercase();
        let daily = self.endpoint.route == Route::GoogleAiPlan
            && (lower.contains("perday") || lower.contains("per day"));
        let error = ClientError::Status {
            status,
            body,
            hint: None,
        };
        Err(if refreshed || (!daily && error.retryable()) {
            Attempt::Retry(error, status_class(status))
        } else if failure == Failure::ServiceDisabled {
            Attempt::ServiceDisabled(error)
        } else {
            Attempt::Fatal(error)
        })
    }

    fn next_retry(
        &self,
        err: Attempt,
        attempt: u32,
        delay: &mut Duration,
        retries: &mut u32,
        stalled: &mut bool,
        disabled: &mut std::slice::Iter<'_, Duration>,
    ) -> Result<(ClientError, &'static str, Duration, u64), ClientError> {
        match err {
            Attempt::Fatal(e) => Err(e),
            Attempt::Retry(e, "stream_timeout") if *stalled => Err(e),
            Attempt::ServiceDisabled(e) => {
                let Some(&wait) = disabled.next() else {
                    return Err(e);
                };
                let rem = u64::try_from(disabled.len()).unwrap_or(0);
                let max = u64::from(attempt).saturating_add(rem).saturating_add(1);
                Ok((e, "http", wait, max))
            }
            Attempt::Retry(e, class) => {
                if *retries >= self.retry.max_retries {
                    return Err(e);
                }
                *stalled |= class == "stream_timeout";
                let wait = *delay;
                *delay = delay.saturating_mul(self.retry.multiplier);
                let max =
                    u64::from(attempt).saturating_add(u64::from(self.retry.max_retries - *retries));
                *retries += 1;
                Ok((e, class, wait, max))
            }
        }
    }

    fn disabled_delays(&self) -> std::slice::Iter<'_, Duration> {
        match self.endpoint.route {
            Route::Antigravity { .. } | Route::GoogleAiPlan => [].iter(),
            _ => self.retry.service_disabled.iter(),
        }
    }

    pub async fn json(&self, method: Method, path: &str, body: &str) -> Result<Value, ClientError> {
        let payload = Payload::Ready(RequestBody::from(body.to_owned()));
        self.json_payload(method, path, &payload, Hint::Request(body))
            .await
    }

    async fn json_payload(
        &self,
        method: Method,
        path: &str,
        payload: &Payload<'_>,
        hint: Hint<'_>,
    ) -> Result<Value, ClientError> {
        let (mut delay, mut retries, mut attempt, mut stalled) =
            (self.retry.initial, 0u32, 1u32, false);
        let mut disabled = self.disabled_delays();
        let resp = loop {
            match self.send_once(method.clone(), path, payload).await {
                Ok(v) => break v,
                Err(err) => match self.next_retry(
                    err,
                    attempt,
                    &mut delay,
                    &mut retries,
                    &mut stalled,
                    &mut disabled,
                ) {
                    Ok((_, _, wait, _)) => {
                        nanocode_platform::sleep(wait).await;
                        attempt = attempt.saturating_add(1);
                    }
                    Err(e) => return Err(self.with_hint(e, path, hint)),
                },
            }
        };
        let bytes = collect_body(resp.body)
            .await
            .map_err(|e| ClientError::Transport(e.detail().to_owned()))?;
        serde_json::from_slice(&bytes).map_err(|e| ClientError::Decode(e.to_string()))
    }

    fn request_body<'a>(
        &self,
        model: &str,
        body: &'a str,
        kind: GenerateKind,
        resolved_project: Option<&str>,
    ) -> Result<Cow<'a, str>, ClientError> {
        let project = match &self.endpoint.route {
            Route::Antigravity { project } => self.sub_project(project, resolved_project),
            Route::GoogleAiPlan => return plan::request(model, body).map(Cow::Owned),
            Route::GeminiApi => {
                if self.is_default_gemini_api()
                    && !mutated(Mutation::GeminiApiSessionIdOmitted)
                    && let Ok(mut req) =
                        serde_json::from_str::<serde_json::Map<String, Value>>(body)
                    && !req.contains_key("sessionId")
                    && let Some(c) = req
                        .get("labels")
                        .and_then(|l| jstr(l, "cascade_id"))
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                {
                    req.insert("sessionId".into(), Value::String(session_identity(&c)));
                    return Ok(Cow::Owned(Value::Object(req).to_string()));
                }
                return Ok(Cow::Borrowed(body));
            }
            _ => return Ok(Cow::Borrowed(body)),
        };
        let mut req: serde_json::Map<String, Value> =
            serde_json::from_str(body).map_err(|e| ClientError::InvalidRequest(e.to_string()))?;
        req.remove("serviceAccount");
        let has_thinking = req
            .get("generationConfig")
            .and_then(|c| c.pointer("/thinkingConfig/thinkingLevel"))
            .is_some();
        check_sub_model(model, has_thinking)?;
        if req.contains_key("cachedContent") {
            return Err(ClientError::InvalidRequest(
                "Antigravity subscription requests do not support explicit cachedContent".into(),
            ));
        }
        let label = |k| req.get("labels").and_then(|l| jstr(l, k));
        let cascade = label("cascade_id").map(str::to_owned);
        let session = self.resolve_session(cascade.as_deref())?;
        let step = label("last_step_index")
            .and_then(|i| i.parse::<i32>().ok())
            .and_then(|i| i.checked_add(1));
        let request_id = format_request_id(cascade.as_deref(), label("trajectory_id"), step)?;
        req.entry("sessionId")
            .or_insert_with(|| Value::String(session));
        let model = if matches!(kind, GenerateKind::Agent) {
            resolve_neon(model, req.get("generationConfig"))?
        } else {
            model
        };
        let req_type = match kind {
            GenerateKind::Agent => "agent",
            GenerateKind::WebSearch => "web_search",
        };
        let mut wrapped = serde_json::json!({
            "model": model, "request": req, "userAgent": "antigravity", "requestType": req_type, "requestId": request_id,
        });
        if !project.is_empty() {
            wrapped["project"] = Value::String(project.into_owned());
        }
        Ok(Cow::Owned(wrapped.to_string()))
    }

    pub async fn generate(&self, model: &str, body: &str) -> Result<Reply, ClientError> {
        self.generate_kind(model, body, GenerateKind::Agent).await
    }

    pub async fn generate_web_search(&self, model: &str, body: &str) -> Result<Reply, ClientError> {
        if !matches!(self.endpoint.route, Route::Antigravity { .. })
            || mutated(Mutation::WebSearchUsesAgent)
        {
            return self.generate(model, body).await;
        }
        let Auth::Subscription(auth) = &self.endpoint.auth else {
            return Err(ClientError::InvalidRequest(
                "Antigravity web search requires subscription authentication".into(),
            ));
        };
        let model = auth.web_search_model().await.map_err(|e| match e {
            SearchModelError::Fetch(d) => ClientError::SubscriptionAuth(d),
            SearchModelError::Missing => {
                ClientError::Decode("Antigravity model catalog has no web search model".into())
            }
        })?;
        self.generate_kind(&model, body, GenerateKind::WebSearch)
            .await
    }

    async fn generate_kind(
        &self,
        model: &str,
        body: &str,
        kind: GenerateKind,
    ) -> Result<Reply, ClientError> {
        if self.endpoint.route == Route::GoogleAiPlan {
            return self.stream(model, body, &mut |_| {}).await;
        }
        let path = self.endpoint.model_path(model, "generateContent");
        let value = if matches!(self.endpoint.auth, Auth::Subscription(_)) {
            let p = Payload::Raw { model, body, kind };
            self.json_payload(Method::POST, &path, &p, Hint::Model(model))
                .await?
        } else {
            self.json(
                Method::POST,
                &path,
                &self.request_body(model, body, kind, None)?,
            )
            .await?
        };
        let response = match self.endpoint.route {
            Route::Antigravity { .. } => {
                serde_json::from_value::<SubscriptionResponse>(value).map(|w| w.response)
            }
            _ => serde_json::from_value::<GenerateResponse>(value),
        }
        .map_err(|e| ClientError::Decode(e.to_string()))?;
        let (mut reply, mut chunks) = (Reply::default(), Vec::new());
        absorb(&mut reply, response, &mut chunks)?;
        reply.parts = merge_parts(chunks);
        Ok(reply)
    }

    async fn stream_parts(
        &self,
        model: &str,
        payload: &Payload<'_>,
        on_part: &mut (dyn FnMut(&Part) + Send),
    ) -> Result<Reply, ClientError> {
        self.stream_request(model, payload, StreamRetry::BeforeParts, &mut |e| {
            if let StreamEvent::Part(p) = e {
                on_part(p);
            }
        })
        .await
        .map(|(r, _, _)| r)
    }

    pub async fn stream(
        &self,
        model: &str,
        body: &str,
        on_part: &mut (dyn FnMut(&Part) + Send),
    ) -> Result<Reply, ClientError> {
        let payload = if matches!(self.endpoint.auth, Auth::Subscription(_)) {
            Payload::Raw {
                model,
                body,
                kind: GenerateKind::Agent,
            }
        } else {
            Payload::Ready(RequestBody::from(
                self.request_body(model, body, GenerateKind::Agent, None)?
                    .into_owned(),
            ))
        };
        self.stream_parts(model, &payload, on_part).await
    }

    pub async fn stream_contents(
        &self,
        model: &str,
        body: ContentsBody,
        facts: &BodyFacts,
        on_part: &mut (dyn FnMut(&Part) + Send),
    ) -> Result<Reply, ClientError> {
        let payload = if mutated(Mutation::SubscriptionStaleProject) {
            Payload::Ready(self.contents_body(model, body, facts, None)?)
        } else {
            self.stream_payload(model, body, facts)?
        };
        self.stream_parts(model, &payload, on_part).await
    }

    pub async fn stream_contents_events(
        &self,
        model: &str,
        body: ContentsBody,
        facts: &BodyFacts,
        on_event: &mut (dyn FnMut(StreamEvent<'_>) + Send),
    ) -> Result<(Reply, u32), ClientError> {
        self.stream_contents_with_tier(model, body, facts, on_event)
            .await
            .map(|(r, a, _)| (r, a))
    }

    pub async fn stream_contents_with_tier(
        &self,
        model: &str,
        body: ContentsBody,
        facts: &BodyFacts,
        on_event: &mut (dyn FnMut(StreamEvent<'_>) + Send),
    ) -> Result<(Reply, u32, Option<bool>), ClientError> {
        let payload = self.stream_payload(model, body, facts)?;
        self.stream_request(model, &payload, StreamRetry::RestartIncomplete, on_event)
            .await
    }

    fn stream_payload<'a>(
        &self,
        model: &'a str,
        body: ContentsBody,
        facts: &'a BodyFacts,
    ) -> Result<Payload<'a>, ClientError> {
        if matches!(self.endpoint.auth, Auth::Subscription(_)) {
            Ok(Payload::Contents { model, body, facts })
        } else {
            self.contents_body(model, body, facts, None)
                .map(Payload::Ready)
        }
    }

    fn contents_body(
        &self,
        model: &str,
        body: ContentsBody,
        facts: &BodyFacts,
        resolved_project: Option<&str>,
    ) -> Result<RequestBody, ClientError> {
        let stream = cfg!(target_family = "wasm");
        let enc =
            |e: std::io::Error| ClientError::InvalidRequest(format!("encode the request: {e}"));
        let cascade = facts
            .trajectory
            .as_ref()
            .map(|t| t.cascade.as_str())
            .filter(|s| !s.is_empty());
        let project = match &self.endpoint.route {
            Route::Antigravity { project } => self.sub_project(project, resolved_project),
            Route::GoogleAiPlan => {
                return plan::request(model, &body.encode().map_err(enc)?).map(RequestBody::from);
            }
            Route::GeminiApi => {
                if self.is_default_gemini_api()
                    && !mutated(Mutation::GeminiApiSessionIdOmitted)
                    && let Some(c) = cascade
                {
                    let field = format!(", \"sessionId\":{}", Value::String(session_identity(c)));
                    return body
                        .wrapped("", &field, "")
                        .into_request_body(stream)
                        .map_err(enc);
                }
                return body.into_request_body(stream).map_err(enc);
            }
            _ => return body.into_request_body(stream).map_err(enc),
        };
        let settings;
        let model = if model == "gemini-4-neon" && !mutated(Mutation::NeonAliasUnresolved) {
            settings = body
                .settings()
                .map_err(|e| ClientError::InvalidRequest(e.to_string()))?;
            resolve_neon(model, settings.get("generationConfig"))?
        } else {
            model
        };
        check_sub_model(model, facts.thinking_level)?;
        let session = self.resolve_session(cascade)?;
        let step = facts
            .trajectory
            .as_ref()
            .and_then(|t| i32::try_from(t.step).ok()?.checked_add(1));
        let req_id = format_request_id(
            cascade,
            facts.trajectory.as_ref().map(|t| t.id.as_str()),
            step,
        )?;
        let js = |s: &str| Value::String(s.to_owned()).to_string();
        let mut suffix = format!(
            ",\"userAgent\":\"antigravity\",\"requestType\":\"agent\",\"requestId\":{}",
            js(&req_id)
        );
        if !project.is_empty() {
            suffix.push_str(",\"project\":");
            suffix.push_str(&js(&project));
        }
        suffix.push('}');
        let prefix = format!("{{\"model\":{},\"request\":", js(model));
        let field = format!(", \"sessionId\":{}", js(&session));
        body.wrapped(&prefix, &field, &suffix)
            .into_request_body(stream)
            .map_err(enc)
    }

    async fn stream_request(
        &self,
        model: &str,
        payload: &Payload<'_>,
        retry: StreamRetry,
        on_event: &mut (dyn FnMut(StreamEvent<'_>) + Send),
    ) -> Result<(Reply, u32, Option<bool>), ClientError> {
        let path = self
            .endpoint
            .model_path(model, "streamGenerateContent?alt=sse");
        let hint = Hint::Model(model);
        let (mut delay, mut retries, mut attempt, mut stalled) =
            (self.retry.initial, 0u32, 1u32, false);
        let mut disabled = self.disabled_delays();
        let wrapped = matches!(self.endpoint.route, Route::Antigravity { .. });
        let stream_retry = if mutated(Mutation::PartialStreamFatal) {
            StreamRetry::BeforeParts
        } else {
            retry
        };
        loop {
            on_event(StreamEvent::AttemptStarted { attempt });
            let started = nanocode_platform::now();
            let outcome = match self.send_once(Method::POST, &path, payload).await {
                Ok(resp) => {
                    let send_ns = u64::try_from(nanocode_platform::elapsed(started).as_nanos())
                        .unwrap_or(u64::MAX);
                    on_event(StreamEvent::ResponseHeaders { attempt, send_ns });
                    if self.endpoint.route == Route::GoogleAiPlan {
                        plan_events(resp.body, on_event).await.map(|r| (r, None))
                    } else {
                        generate_events(resp, wrapped, stream_retry, on_event).await
                    }
                }
                Err(err) => Err(err),
            };
            let err = match outcome {
                Ok((reply, priority)) => return Ok((reply, attempt, priority)),
                Err(err) => err,
            };
            let (mut error, error_class, wait, max_attempts) = match self.next_retry(
                err,
                attempt,
                &mut delay,
                &mut retries,
                &mut stalled,
                &mut disabled,
            ) {
                Ok(step) => step,
                Err(e) => return Err(self.with_hint(e, &path, hint)),
            };
            let next_attempt = attempt.saturating_add(1);
            if mutated(Mutation::RetryHintKept) {
                error = self.with_hint(error, &path, hint);
            }
            on_event(StreamEvent::Retrying {
                attempt,
                next_attempt,
                max_attempts,
                delay: wait,
                error: &error,
                error_class,
            });
            nanocode_platform::sleep(wait).await;
            attempt = next_attempt;
        }
    }
}

async fn read_sse(
    mut body: Body,
    mut on_item: impl FnMut(Result<&str, &nanocode_http::layer::Error>) -> Result<(), Attempt>,
) -> Result<(), Attempt> {
    let mut decoder = SseDecoder::default();
    loop {
        let (events, done) = match body.next().await {
            Some(Ok(bytes)) => (decoder.push(&bytes), false),
            Some(Err(e)) => return on_item(Err(&e)),
            None => (decoder.finish(), true),
        };
        for ev in events {
            let trimmed = ev.trim();
            if !trimmed.is_empty() && trimmed != "[DONE]" {
                on_item(Ok(&ev))?;
            }
        }
        if done {
            return Ok(());
        }
    }
}

async fn generate_events(
    response: nanocode_http::layer::Response,
    wrapped: bool,
    retry: StreamRetry,
    on_event: &mut (dyn FnMut(StreamEvent<'_>) + Send),
) -> Result<(Reply, Option<bool>), Attempt> {
    let mut priority = response
        .headers
        .get("x-gemini-service-tier")
        .and_then(|v| v.to_str().ok())
        .and_then(priority_tier);
    let (mut reply, mut chunks, mut delivered) = (Reply::default(), Vec::new(), false);
    read_sse(response.body, |item| match item {
        Err(e) => {
            if delivered && reply.finish_reason.is_none() && e.is_timeout() && !e.is_interrupted() {
                Err(Attempt::Retry(
                    ClientError::Transport(e.detail().to_owned()),
                    "stream_timeout",
                ))
            } else {
                Err(Attempt::transport(e, retry.permits(delivered, &reply)))
            }
        }
        Ok(event) => {
            if priority.is_none() && event.contains("\"serviceTier\"") {
                priority = serde_json::from_str::<Value>(event)
                    .ok()
                    .and_then(|v| jptr(&v, "/usageMetadata/serviceTier").and_then(priority_tier));
            }
            let resp = stream_response(event, wrapped, retry.permits(delivered, &reply))?;
            let start = chunks.len();
            absorb(&mut reply, resp, &mut chunks).map_err(Attempt::Fatal)?;
            delivered |= wrapped && reply.finish_reason.is_some();
            for part in &chunks[start..] {
                delivered = true;
                on_event(StreamEvent::Part(part));
            }
            Ok(())
        }
    })
    .await?;
    if reply.finish_reason.is_none() {
        let msg = if delivered {
            "stream ended before finishReason"
        } else {
            "stream ended without a candidate"
        };
        let error = ClientError::Decode(msg.into());
        return Err(if retry.permits(delivered, &reply) {
            Attempt::Retry(error, "incomplete_stream")
        } else {
            Attempt::Fatal(error)
        });
    }
    reply.parts = merge_parts(chunks);
    Ok((reply, priority))
}

#[derive(Clone, Copy)]
enum StreamRetry {
    BeforeParts,
    RestartIncomplete,
}

impl StreamRetry {
    const fn permits(self, delivered: bool, reply: &Reply) -> bool {
        !delivered || (matches!(self, Self::RestartIncomplete) && reply.finish_reason.is_none())
    }
}

fn stream_response(
    event: &str,
    wrapped: bool,
    retryable: bool,
) -> Result<GenerateResponse, Attempt> {
    if event.contains("\"error\"")
        && let Ok(frame) = serde_json::from_str::<Value>(event)
        && let Some(body) = (if wrapped && frame.get("error").is_none() {
            frame.get("response")
        } else {
            Some(&frame)
        })
        && let Some(err) = body.get("error")
    {
        let client_err = match ju64(err, "code").and_then(|c| u16::try_from(c).ok()) {
            Some(status) => ClientError::Status {
                status,
                body: body.to_string(),
                hint: None,
            },
            None => ClientError::Decode(err.to_string()),
        };
        return Err(match &client_err {
            ClientError::Status { status, .. } if retryable && client_err.retryable() => {
                let class = status_class(*status);
                Attempt::Retry(client_err, class)
            }
            _ => Attempt::Fatal(client_err),
        });
    }
    let res = if wrapped {
        serde_json::from_str::<SubscriptionResponse>(event).map(|w| w.response)
    } else {
        serde_json::from_str::<GenerateResponse>(event)
    };
    res.map_err(|e| Attempt::Fatal(ClientError::Decode(format!("{e}: {event}"))))
}

const fn priority_tier(v: &str) -> Option<bool> {
    if v.eq_ignore_ascii_case("priority") {
        Some(true)
    } else if v.eq_ignore_ascii_case("standard") {
        Some(false)
    } else {
        None
    }
}

async fn plan_events(
    body: Body,
    on_event: &mut (dyn FnMut(StreamEvent<'_>) + Send),
) -> Result<Reply, Attempt> {
    let (mut stream, mut chunks) = (plan::Stream::default(), Vec::new());
    read_sse(body, |item| match item {
        Err(e) => Err(Attempt::transport(e, chunks.is_empty())),
        Ok(ev) => {
            for part in stream.event(ev).map_err(Attempt::Fatal)? {
                on_event(StreamEvent::Part(&part));
                chunks.push(part);
            }
            Ok(())
        }
    })
    .await?;
    let Some((finish_reason, usage)) = stream.finish().map_err(Attempt::Fatal)? else {
        let error = ClientError::Decode(
            "the Interactions stream ended before interaction.completed".into(),
        );
        return Err(if chunks.is_empty() {
            Attempt::Retry(error, "incomplete_stream")
        } else {
            Attempt::Fatal(error)
        });
    };
    Ok(Reply {
        parts: merge_parts(chunks),
        usage,
        finish_reason: Some(finish_reason),
        model_version: None,
        grounding: None,
    })
}

#[derive(serde::Deserialize)]
struct SubscriptionResponse {
    response: GenerateResponse,
}

enum Attempt {
    Retry(ClientError, &'static str),
    ServiceDisabled(ClientError),
    Fatal(ClientError),
}

impl Attempt {
    fn transport(error: &nanocode_http::layer::Error, retryable: bool) -> Self {
        if error.is_interrupted() {
            return Self::Fatal(ClientError::Interrupted(error.detail().into()));
        }
        let c = ClientError::Transport(error.detail().into());
        if !retryable {
            Self::Fatal(c)
        } else if error.is_timeout() {
            Self::Retry(c, "transport_timeout")
        } else {
            Self::Retry(c, "transport")
        }
    }
}

const fn status_class(status: u16) -> &'static str {
    match status {
        408 => "http_timeout",
        429 => "http_rate_limit",
        500 | 502 | 503 | 504 => "http_server",
        _ => "http",
    }
}

fn absorb(
    reply: &mut Reply,
    response: GenerateResponse,
    chunks: &mut Vec<Part>,
) -> Result<(), ClientError> {
    if let Some(fb) = response.prompt_feedback.as_ref()
        && let Some(reason) = jstr(fb, "blockReason")
            .or_else(|| jstr(fb, "block_reason"))
            .filter(|r| !r.is_empty() && !r.eq_ignore_ascii_case("BLOCK_REASON_UNSPECIFIED"))
    {
        let msg = jstr(fb, "blockReasonMessage")
            .or_else(|| jstr(fb, "block_reason_message"))
            .map(str::trim)
            .filter(|m| !m.is_empty());
        return Err(ClientError::Blocked(match msg {
            Some(m) => format!("prompt blocked ({reason}): {m}"),
            None => format!("prompt blocked ({reason})"),
        }));
    }
    if let Some(u) = response.usage_metadata {
        reply.usage = u;
    }
    if response.model_version.is_some() {
        reply.model_version = response.model_version;
    }
    if let Some(c) = response.candidates.into_iter().next() {
        if let Some(content) = c.content {
            chunks.extend(content.into_parts());
        }
        if c.finish_reason.is_some() {
            reply.finish_reason = c.finish_reason;
        }
        if c.grounding_metadata.is_some() {
            reply.grounding = c.grounding_metadata;
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Hint<'a> {
    Request(&'a str),
    Model(&'a str),
}

#[derive(Clone, Debug, Default)]
pub struct BodyFacts {
    pub thinking_level: bool,
    pub trajectory: Option<Trajectory>,
}

#[derive(Clone, Debug, Default)]
pub struct Trajectory {
    pub cascade: String,
    pub id: String,
    pub step: u64,
}
