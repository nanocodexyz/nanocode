use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nanocode_digest::Sha256;
use nanocode_http::types::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use nanocode_platform::UNIX_EPOCH;
use nanocode_sync::SingleFlight;
use nanocode_sys::base64::URL_SAFE_NO_PAD;
use nanocode_url::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{ClaudeAuthFuture, ClaudeAuthProvider, ClaudeAuthUnavailable};
use ClaudeSubscriptionError as E;

pub const CLAUDE_OAUTH_BETA: &str = "oauth-2025-04-20";
const DEFAULT_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const MAX_BYTES: usize = 64 * 1024;
const LOGIN_TTL: u64 = 15 * 60 * 1000;
const RETRIES: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaudeSubscriptionError {
    Host,
    Invalid,
    LoginRequired,
    ExchangeUncertain,
    ProviderRejected,
    AccountOnHold,
    Conflict,
}
impl fmt::Display for ClaudeSubscriptionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Host => "Claude subscription host capability failed",
            Self::Invalid => "invalid Claude OAuth configuration, state, or response",
            Self::LoginRequired => "Claude subscription login is required",
            Self::ExchangeUncertain => "Claude OAuth token exchange is in progress or uncertain; start a new login to recover",
            Self::ProviderRejected => "Claude OAuth provider rejected the exchange",
            Self::AccountOnHold => "Claude account is on hold",
            Self::Conflict => "Claude subscription state changed concurrently",
        })
    }
}
impl std::error::Error for ClaudeSubscriptionError {}
type Result<T> = std::result::Result<T, ClaudeSubscriptionError>;

#[derive(Clone, Copy, Debug)]
pub struct ClaudeSubscriptionHostError;
impl fmt::Display for ClaudeSubscriptionHostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Claude subscription host failed")
    }
}
impl std::error::Error for ClaudeSubscriptionHostError {}

#[derive(Clone, Default)]
pub struct ClaudeSubscriptionStoreValue {
    pub revision: u64,
    pub payload: Option<String>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaudeSubscriptionCommit {
    Committed(u64),
    Conflict(u64),
}

pub struct ClaudeSubscriptionHttpRequest {
    method: &'static str,
    url: String,
    headers: HeaderMap,
    body: String,
    timeout_millis: u64,
}
impl ClaudeSubscriptionHttpRequest {
    pub const fn method(&self) -> &'static str {
        self.method
    }
    pub fn url(&self) -> &str {
        &self.url
    }
    pub const fn headers(&self) -> &HeaderMap {
        &self.headers
    }
    pub const fn content_type(&self) -> &'static str {
        "application/json"
    }
    pub fn body(&self) -> &str {
        &self.body
    }
    pub const fn max_response_bytes(&self) -> usize {
        MAX_BYTES
    }
    pub const fn timeout_millis(&self) -> u64 {
        self.timeout_millis
    }
}

pub struct ClaudeSubscriptionHttpResponse {
    pub status: u16,
    pub body: String,
}

#[cfg(not(target_family = "wasm"))]
impl ClaudeSubscriptionHttpRequest {
    pub async fn send(
        &self,
        client: &nanocode_http::Client,
    ) -> std::result::Result<ClaudeSubscriptionHttpResponse, nanocode_http::BoundedError> {
        let method = nanocode_http::Method::from_bytes(self.method.as_bytes())
            .map_err(nanocode_http::BoundedError::Method)?;
        let req = client
            .request(method, &self.url)
            .headers(self.headers.clone())
            .header("content-type", self.content_type())
            .body(self.body.clone())
            .timeout(Duration::from_millis(self.timeout_millis));
        let (status, body) = nanocode_http::bounded_text(req, MAX_BYTES).await?;
        Ok(ClaudeSubscriptionHttpResponse { status, body })
    }
}

macro_rules! redacted_debug {
    ($($kind:ty),+ $(,)?) => {$(impl fmt::Debug for $kind {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(concat!(stringify!($kind), "([redacted])"))
        }
    })+};
}
redacted_debug!(
    ClaudeSubscriptionStoreValue,
    ClaudeSubscriptionHttpRequest,
    ClaudeSubscriptionHttpResponse,
    ClaudeLogin,
    ClaudeSubscription
);

pub trait ClaudeSubscriptionHost: Send + Sync + 'static {
    fn load<'a>(
        &'a self,
        key: &'a str,
    ) -> ClaudeAuthFuture<
        'a,
        std::result::Result<ClaudeSubscriptionStoreValue, ClaudeSubscriptionHostError>,
    >;
    fn compare_and_swap<'a>(
        &'a self,
        key: &'a str,
        expected_revision: u64,
        payload: &'a str,
    ) -> ClaudeAuthFuture<
        'a,
        std::result::Result<ClaudeSubscriptionCommit, ClaudeSubscriptionHostError>,
    >;
    fn request(
        &self,
        request: ClaudeSubscriptionHttpRequest,
    ) -> ClaudeAuthFuture<
        '_,
        std::result::Result<ClaudeSubscriptionHttpResponse, ClaudeSubscriptionHostError>,
    >;
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClaudeSubscriptionConfig {
    pub authorize_url: String,
    pub token_url: String,
    pub profile_url: String,
    pub manual_redirect_uri: String,
    pub client_id: String,
    pub scopes: Vec<String>,
    pub refresh_margin_millis: u64,
    pub login_ttl_millis: u64,
    pub allow_loopback_http: bool,
}
impl Default for ClaudeSubscriptionConfig {
    fn default() -> Self {
        Self {
            authorize_url: "https://claude.com/cai/oauth/authorize".into(),
            token_url: "https://platform.claude.com/v1/oauth/token".into(),
            profile_url: "https://api.anthropic.com/api/oauth/profile".into(),
            manual_redirect_uri: "https://platform.claude.com/oauth/code/callback".into(),
            client_id: DEFAULT_CLIENT_ID.into(),
            scopes: "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload user:plugins"
                .split_whitespace().map(str::to_owned).collect(),
            refresh_margin_millis: 5 * 60 * 1000,
            login_ttl_millis: LOGIN_TTL,
            allow_loopback_http: false,
        }
    }
}

#[derive(Clone, Debug)]
pub enum ClaudeLoginMode {
    Manual,
    Callback { redirect_uri: String },
}
#[derive(Clone, Serialize)]
pub struct ClaudeLogin {
    pub authorization_url: String,
    pub expires_at: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ClaudeSubscriptionStatus {
    SignedOut,
    AccountOnHold,
    Pending {
        expires_at: u64,
    },
    Expired,
    ExchangeUncertain,
    Validating,
    Authenticated {
        account_id: String,
        organization_id: String,
        expires_at: u64,
    },
}

#[derive(Clone)]
pub struct ClaudeSubscription {
    inner: Arc<Inner>,
}
struct Inner {
    host: Arc<dyn ClaudeSubscriptionHost>,
    key: String,
    config: ClaudeSubscriptionConfig,
    binding: String,
    resolving: SingleFlight<Result<HeaderMap>>,
}

#[derive(Serialize, Deserialize)]
struct Envelope {
    version: u8,
    binding: String,
    state: State,
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind")]
enum State {
    SignedOut,
    AccountOnHold,
    Pending {
        verifier: String,
        state: String,
        redirect: String,
        expires_at: u64,
    },
    Exchanging,
    Validating {
        token: Token,
        prior: Option<Identity>,
    },
    Ready {
        token: Token,
        identity: Identity,
    },
}
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Identity {
    account: String,
    organization: String,
}
#[derive(Serialize, Deserialize)]
struct Token {
    access: String,
    refresh: String,
    expires_at: u64,
    scopes: Vec<String>,
    refresh_expires_at: Option<u64>,
    expected_account: Option<String>,
    expected_organization: Option<String>,
}
#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: u64,
    refresh_token_expires_in: Option<u64>,
    scope: String,
    token_type: Option<String>,
    account: Option<UuidField>,
    organization: Option<UuidField>,
}
#[derive(Deserialize)]
struct UuidField {
    uuid: String,
}
#[derive(Deserialize)]
struct Profile {
    account: UuidField,
    organization: UuidField,
}

impl ClaudeSubscription {
    pub fn new(
        host: Arc<dyn ClaudeSubscriptionHost>,
        key: impl Into<String>,
        config: ClaudeSubscriptionConfig,
    ) -> Result<Self> {
        for url in [
            &config.authorize_url,
            &config.token_url,
            &config.profile_url,
            &config.manual_redirect_uri,
        ] {
            validate_url(url, config.allow_loopback_http)?;
        }
        let key = key.into();
        let bad = config.client_id.is_empty()
            || config.scopes.is_empty()
            || config
                .scopes
                .iter()
                .any(|s| s.is_empty() || s.chars().any(char::is_whitespace))
            || key.is_empty()
            || config.login_ttl_millis == 0
            || config.login_ttl_millis > LOGIN_TTL;
        if bad {
            return Err(E::Invalid);
        }
        let raw = serde_json::to_vec(&config).map_err(|_| E::Invalid)?;
        let binding = URL_SAFE_NO_PAD.encode(Sha256::digest(&raw));
        Ok(Self {
            inner: Arc::new(Inner {
                host,
                key,
                config,
                binding,
                resolving: SingleFlight::default(),
            }),
        })
    }
    fn cfg(&self) -> &ClaudeSubscriptionConfig {
        &self.inner.config
    }
    async fn load(&self) -> Result<(u64, State)> {
        let stored = self
            .inner
            .host
            .load(&self.inner.key)
            .await
            .map_err(|_| E::Host)?;
        let state = match stored.payload {
            None => State::SignedOut,
            Some(p) => {
                if p.len() > MAX_BYTES {
                    return Err(E::Invalid);
                }
                let env: Envelope = serde_json::from_str(&p).map_err(|_| E::Invalid)?;
                if env.version != 1 || env.binding != self.inner.binding {
                    return Err(E::Invalid);
                }
                env.state
            }
        };
        Ok((stored.revision, state))
    }
    async fn save(&self, rev: u64, state: State) -> Result<u64> {
        let env = Envelope {
            version: 1,
            binding: self.inner.binding.clone(),
            state,
        };
        let payload = serde_json::to_string(&env).map_err(|_| E::Invalid)?;
        if payload.len() > MAX_BYTES {
            return Err(E::Invalid);
        }
        match self
            .inner
            .host
            .compare_and_swap(&self.inner.key, rev, &payload)
            .await
            .map_err(|_| E::Host)?
        {
            ClaudeSubscriptionCommit::Committed(next) if next > rev => Ok(next),
            ClaudeSubscriptionCommit::Committed(_) => Err(E::Invalid),
            ClaudeSubscriptionCommit::Conflict(_) => Err(E::Conflict),
        }
    }
    pub async fn begin_login(&self, mode: ClaudeLoginMode) -> Result<ClaudeLogin> {
        let redirect = match mode {
            ClaudeLoginMode::Manual => self.cfg().manual_redirect_uri.clone(),
            ClaudeLoginMode::Callback { redirect_uri } => {
                validate_url(&redirect_uri, true)?;
                redirect_uri
            }
        };
        let (verifier, state) = (random_secret()?, random_secret()?);
        let expires_at = now().saturating_add(self.cfg().login_ttl_millis);
        let mut auth = Url::parse(&self.cfg().authorize_url).map_err(|_| E::Invalid)?;
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        auth.query_pairs_mut().extend_pairs([
            ("code", "true"),
            ("client_id", &self.cfg().client_id),
            ("response_type", "code"),
            ("redirect_uri", &redirect),
            ("scope", &self.cfg().scopes.join(" ")),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("state", &state),
        ]);
        for _ in 0..RETRIES {
            let (rev, _) = self.load().await?;
            let p = State::Pending {
                verifier: verifier.clone(),
                state: state.clone(),
                redirect: redirect.clone(),
                expires_at,
            };
            match self.save(rev, p).await {
                Ok(_) => {
                    return Ok(ClaudeLogin {
                        authorization_url: auth.into(),
                        expires_at,
                    });
                }
                Err(E::Conflict) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(E::Conflict)
    }
    pub async fn complete_login(&self, callback_or_code: &str) -> Result<ClaudeSubscriptionStatus> {
        let (rev, state) = self.load().await?;
        match state {
            State::Validating { token, prior } => self.resume_validation(rev, token, prior).await?,
            State::Pending {
                verifier,
                state,
                redirect,
                expires_at,
            } => {
                if now() >= expires_at {
                    return Err(E::LoginRequired);
                }
                let code = parse_callback(callback_or_code, &redirect, &state)?;
                let claim = self.save(rev, State::Exchanging).await?;
                let body = json!({
                    "grant_type": "authorization_code",
                    "code": code,
                    "redirect_uri": redirect,
                    "client_id": self.cfg().client_id,
                    "code_verifier": verifier,
                    "state": state,
                });
                self.exchange(claim, body, None, None).await?;
            }
            State::Exchanging => return Err(E::ExchangeUncertain),
            _ => return Err(E::LoginRequired),
        }
        self.status().await
    }
    pub async fn status(&self) -> Result<ClaudeSubscriptionStatus> {
        Ok(match self.load().await?.1 {
            State::SignedOut => ClaudeSubscriptionStatus::SignedOut,
            State::AccountOnHold => ClaudeSubscriptionStatus::AccountOnHold,
            State::Pending { expires_at, .. } if now() < expires_at => {
                ClaudeSubscriptionStatus::Pending { expires_at }
            }
            State::Pending { .. } => ClaudeSubscriptionStatus::Expired,
            State::Exchanging => ClaudeSubscriptionStatus::ExchangeUncertain,
            State::Validating { .. } => ClaudeSubscriptionStatus::Validating,
            State::Ready { token, identity } => ClaudeSubscriptionStatus::Authenticated {
                account_id: identity.account,
                organization_id: identity.organization,
                expires_at: token.expires_at,
            },
        })
    }
    pub async fn logout(&self) -> Result<()> {
        for _ in 0..RETRIES {
            let val = self
                .inner
                .host
                .load(&self.inner.key)
                .await
                .map_err(|_| E::Host)?;
            let refresh = val
                .payload
                .as_deref()
                .and_then(|p| serde_json::from_str::<Envelope>(p).ok())
                .filter(|e| e.binding == self.inner.binding && e.version == 1)
                .and_then(|e| match e.state {
                    State::Ready { token, .. } | State::Validating { token, .. } => {
                        Some(token.refresh)
                    }
                    _ => None,
                });
            match self.save(val.revision, State::SignedOut).await {
                Ok(_) => {
                    if let Some(r) = refresh {
                        let body = json!({ "token": r, "token_type_hint": "refresh_token", "client_id": self.cfg().client_id });
                        let url = format!("{}/revoke", self.cfg().token_url.trim_end_matches('/'));
                        let _ = self.post_json(&url, &body, 5_000).await;
                    }
                    return Ok(());
                }
                Err(E::Conflict) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(E::Conflict)
    }
    async fn request(
        &self,
        method: &'static str,
        url: &str,
        headers: HeaderMap,
        body: String,
        timeout_millis: u64,
    ) -> Result<ClaudeSubscriptionHttpResponse> {
        let req = ClaudeSubscriptionHttpRequest {
            method,
            url: url.into(),
            headers,
            body,
            timeout_millis,
        };
        let resp = self.inner.host.request(req).await.map_err(|_| E::Host)?;
        if resp.body.len() > MAX_BYTES {
            return Err(E::Invalid);
        }
        Ok(resp)
    }
    async fn post_json(
        &self,
        url: &str,
        body: &Value,
        timeout: u64,
    ) -> Result<ClaudeSubscriptionHttpResponse> {
        let mut h = HeaderMap::new();
        h.insert("content-type", HeaderValue::from_static("application/json"));
        self.request("POST", url, h, body.to_string(), timeout)
            .await
    }
    async fn restore(&self, claim: u64, old: Option<Token>, prior: Option<Identity>) {
        if let (Some(token), Some(identity)) = (old, prior) {
            let _ = self.save(claim, State::Ready { token, identity }).await;
        }
    }
    async fn exchange(
        &self,
        mut claim: u64,
        mut body: Value,
        old_token: Option<Token>,
        prior: Option<Identity>,
    ) -> Result<()> {
        let mut resp;
        let mut retried_scope = false;
        loop {
            resp = match self.post_json(&self.cfg().token_url, &body, 30_000).await {
                Ok(r) => r,
                Err(e) => {
                    self.restore(claim, old_token, prior).await;
                    return Err(e);
                }
            };
            if !retried_scope
                && resp.status == 400
                && let Some(old) = &old_token
                && provider_error(&resp.body).as_deref() == Some("invalid_scope")
            {
                retried_scope = true;
                claim = self.save(claim, State::Exchanging).await?;
                body["scope"] = Value::String(old.scopes.join(" "));
                continue;
            }
            break;
        }
        if resp.status != 200 {
            let err = provider_error(&resp.body);
            let on_hold = serde_json::from_str::<Value>(&resp.body)
                .ok()
                .is_some_and(|v| {
                    matches!(v["error"].as_str(), Some("invalid_grant" | "access_denied"))
                        && v["error_description"] == "account_on_hold"
                });
            if matches!(resp.status, 400 | 401 | 403) && on_hold {
                self.save(claim, State::AccountOnHold).await?;
                return Err(E::AccountOnHold);
            }
            if matches!(resp.status, 400 | 401) && err.as_deref() == Some("invalid_grant") {
                self.save(claim, State::SignedOut).await?;
                return Err(E::LoginRequired);
            }
            self.restore(claim, old_token, prior).await;
            return Err(E::ProviderRejected);
        }
        let tr: TokenResponse = serde_json::from_str(&resp.body).map_err(|_| E::Invalid)?;
        let scopes: Vec<String> = tr.scope.split_whitespace().map(str::to_owned).collect();
        let bad_type = tr
            .token_type
            .as_deref()
            .is_some_and(|k| !k.eq_ignore_ascii_case("bearer"));
        if bad_type
            || !["user:profile", "user:inference"]
                .iter()
                .all(|req| scopes.iter().any(|s| s == req))
        {
            return Err(E::Invalid);
        }
        let refresh = tr
            .refresh_token
            .or_else(|| old_token.as_ref().map(|t| t.refresh.clone()))
            .filter(|v| valid_secret(v))
            .ok_or(E::Invalid)?;
        let refresh_expires_at = match (tr.refresh_token_expires_in, &old_token) {
            (Some(s), _) => Some(
                now()
                    .checked_add(s.checked_mul(1000).ok_or(E::Invalid)?)
                    .ok_or(E::Invalid)?,
            ),
            (None, Some(old)) => old.refresh_expires_at,
            (None, None) => Some(now().saturating_add(30 * 24 * 60 * 60 * 1000)),
        };
        bearer(&tr.access_token)?;
        let lifetime = tr.expires_in.checked_mul(1000).ok_or(E::Invalid)?;
        if lifetime <= self.cfg().refresh_margin_millis {
            return Err(E::Invalid);
        }
        let token = Token {
            access: tr.access_token,
            refresh,
            expires_at: now().checked_add(lifetime).ok_or(E::Invalid)?,
            scopes,
            refresh_expires_at,
            expected_account: continuity(
                tr.account.map(|v| v.uuid),
                old_token.as_ref().and_then(|t| t.expected_account.as_ref()),
            )?,
            expected_organization: continuity(
                tr.organization.map(|v| v.uuid),
                old_token
                    .as_ref()
                    .and_then(|t| t.expected_organization.as_ref()),
            )?,
        };
        let next = self.save(claim, State::Validating { token, prior }).await?;
        let (rev, state) = self.load().await?;
        match state {
            State::Validating { token, prior } if rev == next => {
                self.validate_profile(rev, token, prior).await
            }
            _ => Err(E::Conflict),
        }
    }
    async fn validate_profile(
        &self,
        rev: u64,
        mut token: Token,
        prior: Option<Identity>,
    ) -> Result<()> {
        let mut h = token_headers(&token)?;
        h.remove("anthropic-beta");
        h.insert("content-type", HeaderValue::from_static("application/json"));
        h.insert("cache-control", HeaderValue::from_static("no-cache"));
        let resp = self
            .request("GET", &self.cfg().profile_url, h, String::new(), 10_000)
            .await?;
        if resp.status != 200 {
            if resp.status == 401 {
                token.expires_at = 0;
                self.save(rev, State::Validating { token, prior }).await?;
            }
            return Err(E::ProviderRejected);
        }
        let p: Profile = serde_json::from_str(&resp.body).map_err(|_| E::Invalid)?;
        let id = Identity {
            account: p.account.uuid,
            organization: p.organization.uuid,
        };
        let bad = !valid_identity(&id.account)
            || !valid_identity(&id.organization)
            || prior.as_ref().is_some_and(|old| old != &id)
            || token
                .expected_account
                .as_ref()
                .is_some_and(|v| v != &id.account)
            || token
                .expected_organization
                .as_ref()
                .is_some_and(|v| v != &id.organization);
        if bad {
            self.save(rev, State::SignedOut).await?;
            return Err(E::Invalid);
        }
        self.save(
            rev,
            State::Ready {
                token,
                identity: id,
            },
        )
        .await?;
        Ok(())
    }
    async fn resume_validation(
        &self,
        rev: u64,
        token: Token,
        prior: Option<Identity>,
    ) -> Result<()> {
        if token.expires_at.saturating_sub(now()) <= self.cfg().refresh_margin_millis {
            self.refresh_token(rev, token, prior).await
        } else {
            self.validate_profile(rev, token, prior).await
        }
    }
    async fn refresh_token(&self, rev: u64, token: Token, prior: Option<Identity>) -> Result<()> {
        if token.refresh_expires_at.is_some_and(|exp| now() >= exp) {
            self.save(rev, State::SignedOut).await?;
            return Err(E::LoginRequired);
        }
        let mut scopes = if self.cfg().client_id == DEFAULT_CLIENT_ID {
            self.cfg()
                .scopes
                .iter()
                .filter(|s| s.as_str() != "org:create_api_key")
                .cloned()
                .collect()
        } else {
            token.scopes.clone()
        };
        for s in &token.scopes {
            if matches!(s.as_str(), "user:projects:read" | "user:projects:write")
                && !scopes.contains(s)
            {
                scopes.push(s.clone());
            }
        }
        let body = json!({
            "grant_type": "refresh_token",
            "refresh_token": token.refresh,
            "client_id": self.cfg().client_id,
            "scope": scopes.join(" "),
        });
        let claim = self.save(rev, State::Exchanging).await?;
        self.exchange(claim, body, Some(token), prior).await
    }
    async fn resolve_headers(&self) -> Result<HeaderMap> {
        let sub = self.clone();
        self.inner
            .resolving
            .run(|| async move { sub.resolve_loaded().await })
            .await
    }
    #[cfg(not(target_family = "wasm"))]
    pub(crate) async fn ready_headers(&self) -> Option<Result<HeaderMap>> {
        matches!(self.load().await, Ok((_, State::Ready { .. }))).then_some(())?;
        Some(self.resolve_headers().await)
    }
    async fn resolve_loaded(&self) -> Result<HeaderMap> {
        for _ in 0..RETRIES {
            let (rev, state) = self.load().await?;
            match state {
                State::Ready { token, identity } => {
                    if token.expires_at.saturating_sub(now()) > self.cfg().refresh_margin_millis {
                        return token_headers(&token);
                    }
                    match self.refresh_token(rev, token, Some(identity)).await {
                        Err(E::Conflict) => continue,
                        r => r?,
                    }
                }
                State::Validating { token, prior } => {
                    self.resume_validation(rev, token, prior).await?
                }
                State::Exchanging => return Err(E::ExchangeUncertain),
                State::AccountOnHold => return Err(E::AccountOnHold),
                _ => return Err(E::LoginRequired),
            }
        }
        Err(E::Conflict)
    }
    async fn reject(&self, rejected: &HeaderMap) -> Result<bool> {
        for _ in 0..RETRIES {
            let (rev, state) = self.load().await?;
            let State::Ready {
                mut token,
                identity,
            } = state
            else {
                return Ok(false);
            };
            if rejected.get(AUTHORIZATION) != Some(&bearer(&token.access)?) || token.expires_at == 0
            {
                return Ok(true);
            }
            token.expires_at = 0;
            match self.save(rev, State::Ready { token, identity }).await {
                Ok(_) => return Ok(true),
                Err(E::Conflict) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(E::Conflict)
    }
    #[must_use]
    pub const fn settling(self, wait: Duration, poll: Duration) -> ClaudeSettling {
        ClaudeSettling {
            subscription: self,
            wait,
            poll,
            waited: AtomicBool::new(false),
        }
    }
}

pub struct ClaudeSettling {
    subscription: ClaudeSubscription,
    wait: Duration,
    poll: Duration,
    waited: AtomicBool,
}
impl ClaudeAuthProvider for ClaudeSettling {
    fn headers(
        &self,
    ) -> ClaudeAuthFuture<'_, std::result::Result<HeaderMap, ClaudeAuthUnavailable>> {
        Box::pin(async move {
            let err = match self.subscription.headers().await {
                Ok(h) => return Ok(h),
                Err(e) => e,
            };
            if self.waited.swap(true, Ordering::SeqCst) {
                return Err(err);
            }
            let deadline = nanocode_platform::system_time() + self.wait;
            while nanocode_platform::system_time() < deadline {
                nanocode_platform::sleep(self.poll).await;
                match self.subscription.status().await {
                    Ok(ClaudeSubscriptionStatus::Authenticated { .. }) => {
                        if let Ok(h) = self.subscription.headers().await {
                            return Ok(h);
                        }
                    }
                    Ok(
                        ClaudeSubscriptionStatus::ExchangeUncertain
                        | ClaudeSubscriptionStatus::Validating,
                    )
                    | Err(_) => {}
                    Ok(_) => break,
                }
            }
            Err(err)
        })
    }
    fn recover_unauthorized<'a>(
        &'a self,
        r: &'a HeaderMap,
    ) -> ClaudeAuthFuture<'a, std::result::Result<bool, ClaudeAuthUnavailable>> {
        self.subscription.recover_unauthorized(r)
    }
}
impl ClaudeAuthProvider for ClaudeSubscription {
    fn headers(
        &self,
    ) -> ClaudeAuthFuture<'_, std::result::Result<HeaderMap, ClaudeAuthUnavailable>> {
        Box::pin(async move {
            self.resolve_headers()
                .await
                .map_err(|e| ClaudeAuthUnavailable::new(e.to_string()))
        })
    }
    fn recover_unauthorized<'a>(
        &'a self,
        r: &'a HeaderMap,
    ) -> ClaudeAuthFuture<'a, std::result::Result<bool, ClaudeAuthUnavailable>> {
        Box::pin(async move {
            self.reject(r)
                .await
                .map_err(|e| ClaudeAuthUnavailable::new(e.to_string()))
        })
    }
}

pub(crate) fn now() -> u64 {
    nanocode_platform::system_time()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}
fn random_secret() -> Result<String> {
    let mut b = [0; 32];
    nanocode_platform::fill_random(&mut b).map_err(|_| E::Host)?;
    Ok(URL_SAFE_NO_PAD.encode(b))
}
fn valid_secret(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 16 * 1024
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b))
}
fn valid_identity(v: &str) -> bool {
    !v.is_empty() && v.len() <= 256 && !v.chars().any(char::is_control)
}
fn bearer(v: &str) -> Result<HeaderValue> {
    if !valid_secret(v) {
        return Err(E::Invalid);
    }
    let mut h = HeaderValue::from_str(&format!("Bearer {v}")).map_err(|_| E::Invalid)?;
    h.set_sensitive(true);
    Ok(h)
}
fn token_headers(token: &Token) -> Result<HeaderMap> {
    let mut h = HeaderMap::new();
    h.insert(AUTHORIZATION, bearer(&token.access)?);
    h.insert(
        "anthropic-beta",
        HeaderValue::from_static(CLAUDE_OAUTH_BETA),
    );
    Ok(h)
}
fn validate_url(v: &str, loopback: bool) -> Result<Url> {
    let u = Url::parse(v).map_err(|_| E::Invalid)?;
    let lb = matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    let scheme_ok = u.scheme() == "https" || (loopback && lb && u.scheme() == "http");
    if u.host_str().is_none()
        || !u.username().is_empty()
        || u.password().is_some()
        || u.query().is_some()
        || u.fragment().is_some()
        || !scheme_ok
    {
        return Err(E::Invalid);
    }
    Ok(u)
}
fn parse_callback(input: &str, redirect: &str, expected_state: &str) -> Result<String> {
    if input.len() > 16 * 1024 {
        return Err(E::Invalid);
    }
    let (code, state) = if input.contains("://") {
        let (cb, exp) = (
            Url::parse(input).map_err(|_| E::Invalid)?,
            Url::parse(redirect).map_err(|_| E::Invalid)?,
        );
        if cb.origin() != exp.origin()
            || cb.path() != exp.path()
            || cb.fragment().is_some()
            || !cb.username().is_empty()
            || cb.password().is_some()
        {
            return Err(E::Invalid);
        }
        let pairs: Vec<_> = cb.query_pairs().collect();
        if pairs.iter().any(|(k, _)| k == "error") {
            return Err(E::Invalid);
        }
        let one = |name: &str| {
            let mut it = pairs
                .iter()
                .filter(|(k, _)| k == name)
                .map(|(_, v)| v.to_string());
            let v = it.next()?;
            it.next().is_none().then_some(v)
        };
        (
            one("code").ok_or(E::Invalid)?,
            one("state").ok_or(E::Invalid)?,
        )
    } else {
        let (c, s) = input.trim().split_once('#').ok_or(E::Invalid)?;
        (c.to_owned(), s.to_owned())
    };
    if state != expected_state
        || code.is_empty()
        || code.len() > 8192
        || code.chars().any(char::is_control)
    {
        return Err(E::Invalid);
    }
    Ok(code)
}
fn provider_error(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    v.get("error")?
        .as_str()
        .or_else(|| v["error"]["type"].as_str())
        .map(str::to_owned)
}
fn continuity(new: Option<String>, old: Option<&String>) -> Result<Option<String>> {
    if let (Some(n), Some(o)) = (&new, old)
        && n != o
    {
        return Err(E::Invalid);
    }
    Ok(new.or_else(|| old.cloned()))
}
