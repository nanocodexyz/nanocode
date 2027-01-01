use std::{
    fmt,
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use nanocode_sync::SingleFlight;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{
    OpenAiAuth, OpenAiAuthError, OpenAiAuthFuture, OpenAiAuthMode, OpenAiAuthSnapshot,
    OpenAiAuthSource, login_required,
    oauth::{
        AUTH_ISSUER, OAUTH_CLIENT_ID, OAuthTokens, chatgpt_snapshot, decode_id_claims,
        is_permanent_refresh_error, jwt_expiration_millis, refresh_error_code, refresh_request,
        token_endpoint, unix_millis,
    },
};

const LOGIN_TTL_MILLIS: i64 = 15 * 60 * 1_000;
const REFRESH_EARLY_MILLIS: i64 = 5 * 60 * 1_000;
const MAX_RESPONSE_BYTES: usize = 16 * 1_024;

#[cfg(not(target_family = "wasm"))]
pub type SubscriptionFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
#[cfg(target_family = "wasm")]
pub type SubscriptionFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

#[derive(Clone, Debug)]
pub struct SubscriptionHostError {
    detail: Arc<str>,
}

impl fmt::Display for SubscriptionHostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for SubscriptionHostError {}

impl SubscriptionHostError {
    #[must_use]
    pub fn new(detail: impl Into<Arc<str>>) -> Self {
        Self {
            detail: detail.into(),
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SubscriptionStoreValue {
    pub revision: u64,
    pub payload: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SubscriptionCommit {
    Committed(u64),
    Conflict(u64),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SubscriptionHttpRequest {
    method: &'static str,
    url: String,
    content_type: &'static str,
    body: String,
    max_response_bytes: usize,
}

impl SubscriptionHttpRequest {
    #[must_use]
    pub const fn method(&self) -> &'static str {
        self.method
    }

    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    #[must_use]
    pub const fn content_type(&self) -> &'static str {
        self.content_type
    }

    #[must_use]
    pub fn body(&self) -> &str {
        &self.body
    }

    #[must_use]
    pub const fn max_response_bytes(&self) -> usize {
        self.max_response_bytes
    }

    #[cfg(not(target_family = "wasm"))]
    pub async fn send(
        &self,
        client: &nanocode_http::Client,
        timeout: std::time::Duration,
    ) -> Result<SubscriptionHttpResponse, nanocode_http::BoundedError> {
        let method = nanocode_http::Method::from_bytes(self.method.as_bytes())
            .map_err(nanocode_http::BoundedError::Method)?;
        let req = client
            .request(method, &self.url)
            .header("content-type", self.content_type)
            .body(self.body.clone())
            .timeout(timeout);
        let (status, body) = nanocode_http::bounded_text(req, self.max_response_bytes).await?;
        Ok(SubscriptionHttpResponse { status, body })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SubscriptionHttpResponse {
    pub status: u16,
    pub body: String,
}

pub trait ChatGptSubscriptionHost: Send + Sync + 'static {
    fn load<'a>(
        &'a self,
        key: &'a str,
    ) -> SubscriptionFuture<'a, Result<SubscriptionStoreValue, SubscriptionHostError>>;
    fn compare_and_swap<'a>(
        &'a self,
        key: &'a str,
        expected_revision: u64,
        payload: &'a str,
    ) -> SubscriptionFuture<'a, Result<SubscriptionCommit, SubscriptionHostError>>;
    fn request<'a>(
        &'a self,
        request: SubscriptionHttpRequest,
    ) -> SubscriptionFuture<'a, Result<SubscriptionHttpResponse, SubscriptionHostError>>;
}

#[derive(Clone)]
pub struct ChatGptCredentialSeed {
    access_token: String,
    refresh_token: String,
    account_id: String,
    fedramp: bool,
}

impl ChatGptCredentialSeed {
    #[must_use]
    pub fn new(
        access_token: impl Into<String>,
        refresh_token: impl Into<String>,
        account_id: impl Into<String>,
        fedramp: bool,
    ) -> Self {
        Self {
            access_token: access_token.into(),
            refresh_token: refresh_token.into(),
            account_id: account_id.into(),
            fedramp,
        }
    }
}

impl fmt::Debug for ChatGptCredentialSeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChatGptCredentialSeed")
            .field("access_token", &"[redacted]")
            .field("refresh_token", &"[redacted]")
            .field("account_id", &self.account_id)
            .field("fedramp", &self.fedramp)
            .finish()
    }
}

#[derive(Clone)]
pub struct ChatGptCredential {
    access_token: Arc<str>,
    account_id: Arc<str>,
    fedramp: bool,
    revision: u64,
}

impl ChatGptCredential {
    #[must_use]
    pub fn access_token(&self) -> &str {
        &self.access_token
    }

    #[must_use]
    pub fn account_id(&self) -> &str {
        &self.account_id
    }

    #[must_use]
    pub const fn is_fedramp(&self) -> bool {
        self.fedramp
    }

    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }
}

impl fmt::Debug for ChatGptCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChatGptCredential")
            .field("access_token", &"[redacted]")
            .field("account_id", &self.account_id)
            .field("fedramp", &self.fedramp)
            .field("revision", &self.revision)
            .finish()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ChatGptLoginStatus {
    SignedOut,
    Expired,
    Pending {
        #[serde(rename = "verificationUrl")]
        verification_url: String,
        #[serde(rename = "userCode")]
        user_code: String,
        #[serde(rename = "expiresAt")]
        expires_at: i64,
        #[serde(rename = "pollAfterMs")]
        poll_after_ms: i64,
    },
    Authenticated {
        #[serde(rename = "accountId")]
        account_id: String,
        #[serde(rename = "expiresAt")]
        expires_at: Option<i64>,
    },
}

#[derive(Clone, Debug)]
pub enum ChatGptSubscriptionError {
    Host(Arc<str>),
    Invalid(Arc<str>),
    NotAuthenticated,
    LoginRequired(Arc<str>),
    Contended,
}

impl fmt::Display for ChatGptSubscriptionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Host(v) => write!(f, "ChatGPT subscription host failed: {v}"),
            Self::Invalid(v) => write!(f, "invalid ChatGPT subscription state: {v}"),
            Self::NotAuthenticated => f.write_str("ChatGPT subscription is not authenticated"),
            Self::LoginRequired(v) => write!(f, "ChatGPT login is required: {v}"),
            Self::Contended => f.write_str("ChatGPT subscription state remained contended"),
        }
    }
}

impl std::error::Error for ChatGptSubscriptionError {}

fn invalid(msg: impl Into<Arc<str>>) -> ChatGptSubscriptionError {
    ChatGptSubscriptionError::Invalid(msg.into())
}

#[derive(Clone)]
pub struct ChatGptSubscription {
    inner: Arc<SubscriptionInner>,
}

impl fmt::Debug for ChatGptSubscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChatGptSubscription")
            .field("key", &self.inner.key)
            .field("issuer", &self.inner.issuer)
            .finish_non_exhaustive()
    }
}

struct SubscriptionInner {
    host: Arc<dyn ChatGptSubscriptionHost>,
    key: Arc<str>,
    issuer: Arc<str>,
    refreshing: SingleFlight<Result<(), ChatGptSubscriptionError>>,
    known_authenticated: AtomicBool,
}

#[derive(Clone, Default, Deserialize, Serialize)]
struct PersistedState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    credential: Option<StoredCredential>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending: Option<PendingLogin>,
}

impl PersistedState {
    const fn cred(credential: StoredCredential) -> Self {
        Self {
            credential: Some(credential),
            pending: None,
        }
    }

    const fn pend(pending: PendingLogin) -> Self {
        Self {
            credential: None,
            pending: Some(pending),
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct StoredCredential {
    access_token: String,
    refresh_token: String,
    account_id: String,
    fedramp: bool,
    generation: u64,
    expires_at: Option<i64>,
}

#[derive(Clone, Deserialize, Serialize)]
struct PendingLogin {
    device_auth_id: String,
    user_code: String,
    verification_url: String,
    interval_ms: i64,
    next_poll_at: i64,
    expires_at: i64,
}

#[derive(Deserialize)]
struct DeviceCodeResponse {
    device_auth_id: Option<String>,
    user_code: Option<String>,
    usercode: Option<String>,
    interval: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct DeviceTokenResponse {
    authorization_code: Option<String>,
    code_verifier: Option<String>,
}

impl ChatGptSubscription {
    pub async fn open(
        host: impl ChatGptSubscriptionHost,
        key: impl Into<Arc<str>>,
        seed: Option<ChatGptCredentialSeed>,
    ) -> Result<Self, ChatGptSubscriptionError> {
        Self::open_with_issuer(host, key, seed, AUTH_ISSUER).await
    }

    #[doc(hidden)]
    pub async fn open_with_issuer(
        host: impl ChatGptSubscriptionHost,
        key: impl Into<Arc<str>>,
        seed: Option<ChatGptCredentialSeed>,
        issuer: impl Into<Arc<str>>,
    ) -> Result<Self, ChatGptSubscriptionError> {
        let key = key.into();
        if key.trim().is_empty() {
            return Err(invalid("subscription key is empty"));
        }
        let issuer = Arc::<str>::from(issuer.into().trim().trim_end_matches('/'));
        if &*issuer != AUTH_ISSUER && !issuer.starts_with("http://127.0.0.1:") {
            return Err(invalid("issuer must be auth.openai.com"));
        }
        let sub = Self {
            inner: Arc::new(SubscriptionInner {
                host: Arc::new(host),
                key,
                issuer,
                refreshing: SingleFlight::default(),
                known_authenticated: AtomicBool::new(false),
            }),
        };
        let (rev, state) = sub.load().await?;
        if let Some(cred) = &state.credential {
            validate_credential(cred)?;
            if let Some(seed) = seed
                && cred.refresh_token.trim().is_empty()
                && !seed.refresh_token.trim().is_empty()
            {
                let mut next = credential_from_seed(seed)?;
                if next.account_id != cred.account_id {
                    return Err(invalid(
                        "credential seed changed the stored ChatGPT account",
                    ));
                }
                next.generation = cred.generation.wrapping_add(1);
                let acct = next.account_id.clone();
                if matches!(
                    sub.commit(rev, &PersistedState::cred(next)).await?,
                    SubscriptionCommit::Conflict(_)
                ) {
                    let cur = sub
                        .load()
                        .await?
                        .1
                        .credential
                        .ok_or(ChatGptSubscriptionError::Contended)?;
                    validate_credential(&cur)?;
                    if cur.account_id != acct || cur.refresh_token.trim().is_empty() {
                        return Err(ChatGptSubscriptionError::Contended);
                    }
                }
            }
            sub.set_authenticated(true);
        } else if let Some(seed) = seed {
            let state = PersistedState::cred(credential_from_seed(seed)?);
            if matches!(
                sub.commit(rev, &state).await?,
                SubscriptionCommit::Conflict(_)
            ) && sub.load().await?.1.credential.is_none()
            {
                return Err(ChatGptSubscriptionError::Contended);
            }
            sub.set_authenticated(true);
        }
        Ok(sub)
    }

    pub async fn authorization(&self) -> Result<OpenAiAuth, ChatGptSubscriptionError> {
        self.current_snapshot().await?;
        Ok(OpenAiAuth::managed_chatgpt(Arc::new(
            SubscriptionAuthSource(self.clone()),
        )))
    }

    pub async fn credential(&self) -> Result<ChatGptCredential, ChatGptSubscriptionError> {
        let snap = self.current_snapshot().await?;
        Ok(ChatGptCredential {
            access_token: Arc::from(snap.bearer()),
            account_id: Arc::from(snap.account_id().unwrap_or_default()),
            fedramp: snap.is_fedramp(),
            revision: snap.revision(),
        })
    }

    pub async fn recover(
        &self,
        rejected_revision: u64,
    ) -> Result<ChatGptCredential, ChatGptSubscriptionError> {
        self.refresh_if_current(rejected_revision).await?;
        self.credential().await
    }

    pub async fn start_login(&self) -> Result<ChatGptLoginStatus, ChatGptSubscriptionError> {
        let res = self
            .post(
                format!("{}/api/accounts/deviceauth/usercode", self.inner.issuer),
                "application/json",
                serde_json::json!({ "client_id": OAUTH_CLIENT_ID }).to_string(),
            )
            .await?;
        ensure_success(&res, "login start")?;
        let body: DeviceCodeResponse = decode_response(&res)?;
        let device_auth_id = required(body.device_auth_id, "device authorization ID")?;
        let user_code = required(body.user_code.or(body.usercode), "device user code")?;
        let interval_ms = match body.interval.as_ref() {
            Some(serde_json::Value::Number(n)) => n.as_i64(),
            Some(serde_json::Value::String(s)) => s.parse().ok(),
            _ => None,
        }
        .filter(|s| *s > 0)
        .unwrap_or(5)
        .min(30)
            * 1_000;
        let now = unix_millis();
        let pending = PendingLogin {
            device_auth_id,
            user_code,
            verification_url: format!("{}/codex/device", self.inner.issuer),
            interval_ms,
            next_poll_at: now.saturating_add(interval_ms),
            expires_at: now.saturating_add(LOGIN_TTL_MILLIS),
        };
        self.commit_retry(&PersistedState::pend(pending.clone()))
            .await?;
        self.set_authenticated(false);
        Ok(pending_status(&pending, now))
    }

    pub async fn status(&self) -> Result<ChatGptLoginStatus, ChatGptSubscriptionError> {
        let (rev, state) = self.load().await?;
        let now = unix_millis();
        if state.credential.is_some() || state.pending.is_none() {
            return Ok(self.classify_status(&state, now));
        }
        let mut pending = state.pending.unwrap();
        self.set_authenticated(false);
        if pending.expires_at <= now {
            let _ = self.commit(rev, &PersistedState::default()).await?;
            return Ok(ChatGptLoginStatus::Expired);
        }
        if pending.next_poll_at > now {
            return Ok(pending_status(&pending, now));
        }
        pending.next_poll_at = now.saturating_add(pending.interval_ms);
        let claimed_rev = match self
            .commit(rev, &PersistedState::pend(pending.clone()))
            .await?
        {
            SubscriptionCommit::Committed(r) => r,
            SubscriptionCommit::Conflict(_) => {
                return Ok(self.classify_status(&self.load().await?.1, unix_millis()));
            }
        };
        let res = self
            .post(
                format!("{}/api/accounts/deviceauth/token", self.inner.issuer),
                "application/json",
                serde_json::json!({
                    "device_auth_id": pending.device_auth_id,
                    "user_code": pending.user_code,
                })
                .to_string(),
            )
            .await?;
        if matches!(res.status, 403 | 404) {
            return Ok(pending_status(&pending, now));
        }
        ensure_success(&res, "device authorization")?;
        let body: DeviceTokenResponse = decode_response(&res)?;
        let code = required(body.authorization_code, "authorization code")?;
        let verifier = required(body.code_verifier, "PKCE verifier")?;
        let redirect = format!("{}/deviceauth/callback", self.inner.issuer);
        let tok_res = self
            .post(
                token_endpoint(&self.inner.issuer),
                "application/x-www-form-urlencoded",
                nanocode_http::provider::form_encode(&[
                    ("grant_type", "authorization_code"),
                    ("code", &code),
                    ("redirect_uri", &redirect),
                    ("client_id", OAUTH_CLIENT_ID),
                    ("code_verifier", &verifier),
                ]),
            )
            .await?;
        ensure_success(&tok_res, "token exchange")?;
        let cred = credential_from_tokens(decode_response(&tok_res)?, None, 0)?;
        match self
            .commit(claimed_rev, &PersistedState::cred(cred.clone()))
            .await?
        {
            SubscriptionCommit::Committed(_) => {
                self.set_authenticated(true);
                Ok(ChatGptLoginStatus::Authenticated {
                    account_id: cred.account_id,
                    expires_at: cred.expires_at,
                })
            }
            SubscriptionCommit::Conflict(_) => {
                Ok(self.classify_status(&self.load().await?.1, unix_millis()))
            }
        }
    }

    pub async fn logout(&self) -> Result<(), ChatGptSubscriptionError> {
        self.commit_retry(&PersistedState::default()).await?;
        self.set_authenticated(false);
        Ok(())
    }

    fn classify_status(&self, state: &PersistedState, now: i64) -> ChatGptLoginStatus {
        if let Some(cred) = &state.credential {
            self.set_authenticated(true);
            return ChatGptLoginStatus::Authenticated {
                account_id: cred.account_id.clone(),
                expires_at: cred.expires_at,
            };
        }
        self.set_authenticated(false);
        match &state.pending {
            None => ChatGptLoginStatus::SignedOut,
            Some(p) if p.expires_at <= now => ChatGptLoginStatus::Expired,
            Some(p) => pending_status(p, now),
        }
    }

    async fn commit_retry(&self, state: &PersistedState) -> Result<(), ChatGptSubscriptionError> {
        for _ in 0..4 {
            let (rev, _) = self.load().await?;
            if matches!(
                self.commit(rev, state).await?,
                SubscriptionCommit::Committed(_)
            ) {
                return Ok(());
            }
        }
        Err(ChatGptSubscriptionError::Contended)
    }

    async fn load_credential(&self) -> Result<(u64, StoredCredential), ChatGptSubscriptionError> {
        let (rev, state) = self.load().await?;
        let cred = state
            .credential
            .ok_or(ChatGptSubscriptionError::NotAuthenticated)?;
        Ok((rev, cred))
    }

    async fn current_snapshot(&self) -> Result<OpenAiAuthSnapshot, ChatGptSubscriptionError> {
        let (_, cred) = self.load_credential().await?;
        validate_credential(&cred)?;
        if cred
            .expires_at
            .is_some_and(|exp| exp <= unix_millis().saturating_add(REFRESH_EARLY_MILLIS))
        {
            if let Err(error) = self.refresh_if_current(cred.generation).await {
                nanocode_trace::warn!(error = %error, "proactive ChatGPT token refresh failed");
            }
            let (_, refreshed) = self.load_credential().await?;
            return Ok(snapshot(&refreshed));
        }
        Ok(snapshot(&cred))
    }

    async fn refresh_if_current(&self, rejected_gen: u64) -> Result<(), ChatGptSubscriptionError> {
        let sub = self.clone();
        self.inner
            .refreshing
            .run(|| async move { sub.refresh_generation(rejected_gen).await })
            .await
    }

    async fn refresh_generation(&self, rejected_gen: u64) -> Result<(), ChatGptSubscriptionError> {
        let (rev, cur) = self.load_credential().await?;
        if cur.generation != rejected_gen {
            return Ok(());
        }
        if cur.refresh_token.trim().is_empty() {
            return Err(ChatGptSubscriptionError::LoginRequired(Arc::from(
                "the stored credential has no refresh token",
            )));
        }
        let body = serde_json::to_string(&refresh_request(&cur.refresh_token))
            .map_err(|e| invalid(e.to_string()))?;
        let res = self
            .post(token_endpoint(&self.inner.issuer), "application/json", body)
            .await?;
        if !(200..300).contains(&res.status) {
            if self
                .load()
                .await?
                .1
                .credential
                .is_some_and(|c| c.generation != rejected_gen)
            {
                return Ok(());
            }
            let code = refresh_error_code(res.body.as_bytes(), false);
            let permanent = is_permanent_refresh_error(res.status, code.as_deref());
            let detail: Arc<str> = Arc::from(
                code.unwrap_or_else(|| format!("token endpoint returned HTTP {}", res.status)),
            );
            return Err(if permanent {
                ChatGptSubscriptionError::LoginRequired(detail)
            } else {
                ChatGptSubscriptionError::Host(detail)
            });
        }
        let next = credential_from_tokens(
            decode_response(&res)?,
            Some(&cur),
            cur.generation.wrapping_add(1),
        )?;
        if next.account_id != cur.account_id {
            return Err(invalid("the refreshed credential changed accounts"));
        }
        match self.commit(rev, &PersistedState::cred(next)).await? {
            SubscriptionCommit::Committed(_) => Ok(()),
            SubscriptionCommit::Conflict(_) => self
                .load()
                .await?
                .1
                .credential
                .is_some_and(|c| c.account_id == cur.account_id && c.generation != rejected_gen)
                .then_some(())
                .ok_or(ChatGptSubscriptionError::Contended),
        }
    }

    async fn load(&self) -> Result<(u64, PersistedState), ChatGptSubscriptionError> {
        let stored = self
            .inner
            .host
            .load(&self.inner.key)
            .await
            .map_err(|e| ChatGptSubscriptionError::Host(e.detail))?;
        let state = match stored.payload {
            Some(p) => serde_json::from_str(&p)
                .map_err(|e| invalid(format!("host returned malformed state: {e}")))?,
            None => PersistedState::default(),
        };
        Ok((stored.revision, state))
    }

    async fn commit(
        &self,
        expected_rev: u64,
        state: &PersistedState,
    ) -> Result<SubscriptionCommit, ChatGptSubscriptionError> {
        let payload = serde_json::to_string(state).map_err(|e| invalid(e.to_string()))?;
        self.inner
            .host
            .compare_and_swap(&self.inner.key, expected_rev, &payload)
            .await
            .map_err(|e| ChatGptSubscriptionError::Host(e.detail))
    }

    async fn post(
        &self,
        url: String,
        content_type: &'static str,
        body: String,
    ) -> Result<SubscriptionHttpResponse, ChatGptSubscriptionError> {
        let res = self
            .inner
            .host
            .request(SubscriptionHttpRequest {
                method: "POST",
                url,
                content_type,
                body,
                max_response_bytes: MAX_RESPONSE_BYTES,
            })
            .await
            .map_err(|e| ChatGptSubscriptionError::Host(e.detail))?;
        if res.body.len() > MAX_RESPONSE_BYTES {
            return Err(invalid("OAuth response exceeded 16384 bytes"));
        }
        Ok(res)
    }

    fn set_authenticated(&self, value: bool) {
        self.inner
            .known_authenticated
            .store(value, Ordering::Relaxed);
    }
}

struct SubscriptionAuthSource(ChatGptSubscription);

impl OpenAiAuthSource for SubscriptionAuthSource {
    fn validate(&self) -> Result<(), OpenAiAuthError> {
        if self.0.inner.known_authenticated.load(Ordering::Relaxed) {
            Ok(())
        } else {
            Err(login_required("the hosted subscription is signed out"))
        }
    }

    fn snapshot(&self) -> OpenAiAuthFuture<'_, Result<OpenAiAuthSnapshot, OpenAiAuthError>> {
        Box::pin(async move { self.0.current_snapshot().await.map_err(auth_error) })
    }

    fn recover_unauthorized(
        &self,
        rejected: &OpenAiAuthSnapshot,
    ) -> OpenAiAuthFuture<'_, Result<(), OpenAiAuthError>> {
        let (mode, generation) = (rejected.mode(), rejected.revision());
        Box::pin(async move {
            if mode != OpenAiAuthMode::ChatGpt {
                return Err(login_required("authorization mode changed"));
            }
            self.0
                .refresh_if_current(generation)
                .await
                .map_err(auth_error)
        })
    }
}

fn credential_from_seed(
    seed: ChatGptCredentialSeed,
) -> Result<StoredCredential, ChatGptSubscriptionError> {
    let cred = StoredCredential {
        expires_at: jwt_expiration_millis(&seed.access_token),
        access_token: seed.access_token,
        refresh_token: seed.refresh_token,
        account_id: seed.account_id,
        fedramp: seed.fedramp,
        generation: 0,
    };
    validate_credential(&cred)?;
    Ok(cred)
}

fn credential_from_tokens(
    tokens: OAuthTokens,
    prev: Option<&StoredCredential>,
    generation: u64,
) -> Result<StoredCredential, ChatGptSubscriptionError> {
    let access_token = required(tokens.access_token, "access token")?;
    let refresh_token = tokens
        .refresh_token
        .filter(|v| !v.trim().is_empty())
        .or_else(|| prev.map(|c| c.refresh_token.clone()))
        .unwrap_or_default();
    let claims = tokens
        .id_token
        .as_deref()
        .map(|jwt| decode_id_claims(jwt).map_err(invalid))
        .transpose()?;
    let account_id = claims
        .as_ref()
        .and_then(|c| c.account_id.clone())
        .or_else(|| prev.map(|c| c.account_id.clone()))
        .ok_or_else(|| invalid("token response omitted the ChatGPT account ID"))?;
    let fedramp = claims
        .and_then(|c| c.fedramp)
        .or_else(|| prev.map(|c| c.fedramp))
        .unwrap_or(false);
    let cred = StoredCredential {
        expires_at: jwt_expiration_millis(&access_token),
        access_token,
        refresh_token,
        account_id,
        fedramp,
        generation,
    };
    validate_credential(&cred)?;
    Ok(cred)
}

fn validate_credential(cred: &StoredCredential) -> Result<(), ChatGptSubscriptionError> {
    if cred.access_token.trim().is_empty() || cred.account_id.trim().is_empty() {
        return Err(invalid("required credential field is empty"));
    }
    Ok(())
}

fn snapshot(cred: &StoredCredential) -> OpenAiAuthSnapshot {
    chatgpt_snapshot(
        &cred.access_token,
        &cred.account_id,
        cred.fedramp,
        cred.generation,
    )
}

fn pending_status(p: &PendingLogin, now: i64) -> ChatGptLoginStatus {
    ChatGptLoginStatus::Pending {
        verification_url: p.verification_url.clone(),
        user_code: p.user_code.clone(),
        expires_at: p.expires_at,
        poll_after_ms: p.next_poll_at.saturating_sub(now).max(250),
    }
}

fn ensure_success(
    res: &SubscriptionHttpResponse,
    op: &str,
) -> Result<(), ChatGptSubscriptionError> {
    if (200..300).contains(&res.status) {
        Ok(())
    } else {
        Err(ChatGptSubscriptionError::Host(Arc::from(format!(
            "ChatGPT {op} failed with HTTP {}",
            res.status
        ))))
    }
}

fn decode_response<T: DeserializeOwned>(
    res: &SubscriptionHttpResponse,
) -> Result<T, ChatGptSubscriptionError> {
    serde_json::from_str(&res.body)
        .map_err(|e| invalid(format!("OAuth endpoint returned invalid JSON: {e}")))
}

fn required(v: Option<String>, name: &str) -> Result<String, ChatGptSubscriptionError> {
    v.filter(|v| !v.trim().is_empty())
        .ok_or_else(|| invalid(format!("OAuth response omitted the {name}")))
}

fn auth_error(err: ChatGptSubscriptionError) -> OpenAiAuthError {
    match err {
        ChatGptSubscriptionError::NotAuthenticated => {
            login_required("the hosted subscription is signed out")
        }
        ChatGptSubscriptionError::LoginRequired(d) => OpenAiAuthError::LoginRequired(d),
        ChatGptSubscriptionError::Invalid(d) => OpenAiAuthError::Refresh(d),
        ChatGptSubscriptionError::Host(d) => OpenAiAuthError::Unavailable(d),
        ChatGptSubscriptionError::Contended => {
            OpenAiAuthError::Unavailable(Arc::from("subscription state remained contended"))
        }
    }
}
