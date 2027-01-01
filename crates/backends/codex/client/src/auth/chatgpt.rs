use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    fs::{File, OpenOptions, TryLockError},
    io::{self, ErrorKind, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use nanocode_digest::Sha256;
use nanocode_executor::TcpListener;
use nanocode_home::claim::Claimed;
use nanocode_io::{AsyncReadExt, AsyncWriteExt};
use nanocode_platform::{Duration, timeout};
use nanocode_sync::{SingleFlight, Swap};
use nanocode_sys::base64::URL_SAFE_NO_PAD;
use nanocode_trace::Instrument;
use nanocode_url::Url;
use serde::{Deserialize, Serialize};

use super::{
    OpenAiAuth, OpenAiAuthError, OpenAiAuthFuture, OpenAiAuthMode, OpenAiAuthSnapshot,
    OpenAiAuthSource, login_required,
    oauth::{
        AUTH_ISSUER, OAUTH_CLIENT_ID, OAuthTokens, chatgpt_snapshot, decode_id_claims, form_encode,
        is_permanent_refresh_error, jwt_expiration, refresh_error_code, refresh_request,
        token_endpoint, unix_now,
    },
    refresh_err, unavailable,
};

const AUTH_API_BASE_URL: &str = "https://auth.openai.com/api/accounts";
const AUTH_API_BASE_URL_ENV: &str = "CODEX_AUTHAPI_BASE_URL";
const WHOAMI_PATH: &str = "/v1/user-auth-credential/whoami";
const OAUTH_SCOPE: &str =
    "openid profile email offline_access api.connectors.read api.connectors.invoke";
const CALLBACK_PATH: &str = "/auth/callback";
const DEFAULT_CALLBACK_PORT: u16 = 1455;
const CALLBACK_PORTS: [u16; 2] = [DEFAULT_CALLBACK_PORT, 1457];
const REFRESH_EARLY_SECONDS: i64 = 5 * 60;
const LOGIN_TIMEOUT: Duration = Duration::from_mins(5);
const AUTH_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const COMMIT_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
const COMMIT_LOCK_RETRY: Duration = Duration::from_millis(10);
const REFRESH_CLAIM_LIFETIME: Duration = AUTH_REQUEST_TIMEOUT.saturating_add(COMMIT_LOCK_TIMEOUT);
const REFRESH_CLAIM_POLL: Duration = Duration::from_millis(100);
const EXTERNAL_LOGIN_REQUIRED: &str =
    "the ChatGPT access token expired or was rejected; update the externally managed login";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChatGptAuthStatus {
    pub account_id: String,
    pub email: Option<String>,
    pub plan: Option<String>,
    pub fedramp: bool,
}

#[derive(Debug)]
pub enum ChatGptAuthError {
    Storage { path: PathBuf, source: io::Error },
    InvalidStore { path: PathBuf, detail: String },
    InvalidToken(String),
    CallbackUnavailable,
    CallbackTimeout,
    StateMismatch,
    LoginRejected(String),
    TokenExchange(String),
    AccessTokenMetadata(String),
}

impl fmt::Display for ChatGptAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage { path, source } => write!(
                f,
                "failed to access ChatGPT authorization file {}: {source}",
                path.display()
            ),
            Self::InvalidStore { path, detail } => write!(
                f,
                "ChatGPT authorization file {} is invalid: {detail}",
                path.display()
            ),
            Self::InvalidToken(v) => write!(f, "ChatGPT OAuth response was invalid: {v}"),
            Self::CallbackUnavailable => f.write_str(
                "could not listen for the OAuth callback on localhost ports 1455 or 1457",
            ),
            Self::CallbackTimeout => {
                f.write_str("timed out waiting for the ChatGPT OAuth callback")
            }
            Self::StateMismatch => {
                f.write_str("the OAuth callback did not match this login attempt")
            }
            Self::LoginRejected(v) => write!(f, "ChatGPT login was rejected: {v}"),
            Self::TokenExchange(v) => write!(f, "ChatGPT token exchange failed: {v}"),
            Self::AccessTokenMetadata(v) => {
                write!(f, "ChatGPT access-token metadata request failed: {v}")
            }
        }
    }
}

impl std::error::Error for ChatGptAuthError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage { source, .. } => Some(source),
            _ => None,
        }
    }
}

fn storage_err(path: &Path, source: io::Error) -> ChatGptAuthError {
    ChatGptAuthError::Storage {
        path: path.to_path_buf(),
        source,
    }
}

fn invalid_store(path: &Path, detail: impl fmt::Display) -> ChatGptAuthError {
    ChatGptAuthError::InvalidStore {
        path: path.to_path_buf(),
        detail: detail.to_string(),
    }
}

fn rejected(e: impl fmt::Display) -> ChatGptAuthError {
    ChatGptAuthError::LoginRejected(e.to_string())
}

fn exchange_err(e: impl fmt::Display) -> ChatGptAuthError {
    ChatGptAuthError::TokenExchange(e.to_string())
}

fn metadata_err(e: impl fmt::Display) -> ChatGptAuthError {
    ChatGptAuthError::AccessTokenMetadata(e.to_string())
}

pub struct ChatGptLogin {
    issuer: String,
    authorization_url: String,
    redirect_uri: String,
    state: String,
    code_verifier: String,
    auth_file: PathBuf,
    listener: Option<TcpListener>,
    client: nanocode_http::Client,
}

impl fmt::Debug for ChatGptLogin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChatGptLogin")
            .field("issuer", &"[redacted]")
            .field("authorization_url", &"[redacted]")
            .field("redirect_uri", &self.redirect_uri)
            .field("state", &"[redacted]")
            .field("code_verifier", &"[redacted]")
            .field("auth_file", &self.auth_file)
            .finish_non_exhaustive()
    }
}

impl ChatGptLogin {
    pub async fn start(auth_file: impl Into<PathBuf>) -> Result<Self, ChatGptAuthError> {
        start_login(auth_file.into(), AUTH_ISSUER, false).await
    }

    pub async fn start_with_paste_fallback(
        auth_file: impl Into<PathBuf>,
    ) -> Result<Self, ChatGptAuthError> {
        start_login(auth_file.into(), AUTH_ISSUER, true).await
    }

    pub const fn requires_paste(&self) -> bool {
        self.listener.is_none()
    }

    #[must_use]
    pub fn authorization_url(&self) -> &str {
        &self.authorization_url
    }

    pub async fn complete(self) -> Result<ChatGptAuthStatus, ChatGptAuthError> {
        if self.requires_paste() {
            return Err(ChatGptAuthError::CallbackUnavailable);
        }
        self.complete_with_paste(std::future::pending()).await
    }

    pub async fn complete_with_paste(
        self,
        pasted: impl std::future::Future<Output = Option<String>> + Send,
    ) -> Result<ChatGptAuthStatus, ChatGptAuthError> {
        complete_login(self, Box::pin(pasted)).await
    }

    async fn complete_callback(&self, cb: &Url) -> Result<ChatGptAuthStatus, ChatGptAuthError> {
        if cb.path() != CALLBACK_PATH {
            return Err(rejected("invalid callback path"));
        }
        let q: HashMap<_, _> = cb
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if q.get("state") != Some(&self.state) {
            return Err(ChatGptAuthError::StateMismatch);
        }
        if let Some(err) = q.get("error") {
            let detail = q
                .get("error_description")
                .map_or(err.as_str(), String::as_str);
            return Err(rejected(detail));
        }
        let code = q
            .get("code")
            .ok_or_else(|| rejected("missing authorization code"))?;
        let creds = exchange_code(
            &self.client,
            &self.issuer,
            code,
            &self.redirect_uri,
            &self.code_verifier,
        )
        .await?;
        let status = creds.status();
        run_blocking(self.auth_file.clone(), move |path| {
            let _lock = lock_auth_file(path)?;
            write_store(path, &creds)
        })
        .await?;
        Ok(status)
    }
}

#[inline(never)]
fn start_login<'a>(
    auth_file: PathBuf,
    issuer: &'a str,
    paste_fallback: bool,
) -> OpenAiAuthFuture<'a, Result<ChatGptLogin, ChatGptAuthError>> {
    Box::pin(async move {
        let mut bound = None;
        for port in CALLBACK_PORTS {
            if let Ok(listener) = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await {
                bound = Some(listener);
                break;
            }
        }
        let (listener, port) = match bound {
            Some(l) => {
                let port = l
                    .local_addr()
                    .map_err(|_| ChatGptAuthError::CallbackUnavailable)?
                    .port();
                (Some(l), port)
            }
            None if paste_fallback => (None, DEFAULT_CALLBACK_PORT),
            None => return Err(ChatGptAuthError::CallbackUnavailable),
        };
        let redirect_uri = format!("http://localhost:{port}{CALLBACK_PATH}");
        let state = random_urlsafe()?;
        let code_verifier = random_urlsafe()?;
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(code_verifier.as_bytes()));
        let mut url = Url::parse(&format!("{}/oauth/authorize", issuer.trim_end_matches('/')))
            .map_err(rejected)?;
        url.query_pairs_mut().extend_pairs([
            ("response_type", "code"),
            ("client_id", OAUTH_CLIENT_ID),
            ("redirect_uri", &redirect_uri),
            ("scope", OAUTH_SCOPE),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("id_token_add_organizations", "true"),
            ("codex_cli_simplified_flow", "true"),
            ("state", &state),
            ("originator", "nanocode"),
        ]);
        Ok(ChatGptLogin {
            issuer: issuer.to_owned(),
            authorization_url: url.into(),
            redirect_uri,
            state,
            code_verifier,
            auth_file,
            listener,
            client: auth_client()?,
        })
    })
}

enum Callback {
    Browser(String, nanocode_executor::TcpStream),
    Pasted(String),
}

#[inline(never)]
fn complete_login<'a>(
    this: ChatGptLogin,
    pasted: OpenAiAuthFuture<'a, Option<String>>,
) -> OpenAiAuthFuture<'a, Result<ChatGptAuthStatus, ChatGptAuthError>> {
    Box::pin(async move {
        let browser = async {
            match this.listener.as_ref() {
                Some(listener) => receive_callback(listener).await,
                None => std::future::pending().await,
            }
        };
        let callback = timeout(LOGIN_TIMEOUT, async {
            nanocode_sync::select! {
                cb = browser => cb.map(|(t, s)| Callback::Browser(t, s)),
                Some(url) = pasted => Ok(Callback::Pasted(url)),
            }
        })
        .await
        .map_err(|_| ChatGptAuthError::CallbackTimeout)??;
        match callback {
            Callback::Browser(target, mut stream) => {
                let res = match Url::parse(&format!("http://localhost{target}")) {
                    Ok(url) => this.complete_callback(&url).await,
                    Err(err) => Err(rejected(err)),
                };
                let (status, body): (&str, &[u8]) = if res.is_ok() {
                    (
                        "200 OK",
                        b"ChatGPT login completed. You can close this window.",
                    )
                } else {
                    (
                        "400 Bad Request",
                        b"ChatGPT login failed. Return to the terminal for details.",
                    )
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let reply = match stream.write_all(head.as_bytes()).await {
                    Ok(()) => stream.write_all(body).await.map_err(rejected),
                    Err(err) => Err(rejected(err)),
                };
                res.and_then(|s| reply.map(|()| s))
            }
            Callback::Pasted(url) => {
                let cb =
                    Url::parse(&url).map_err(|e| rejected(format!("invalid callback URL: {e}")))?;
                let mut redirect = cb.clone();
                redirect.set_query(None);
                if redirect.as_str() != this.redirect_uri {
                    return Err(rejected(
                        "the callback URL does not match this ChatGPT sign-in",
                    ));
                }
                this.complete_callback(&cb).await
            }
        }
    })
}

pub fn load_chatgpt_auth(auth_file: impl Into<PathBuf>) -> Result<OpenAiAuth, ChatGptAuthError> {
    load_file(auth_file.into(), false)
}

pub(super) fn load_file(
    auth_file: PathBuf,
    explicit: bool,
) -> Result<OpenAiAuth, ChatGptAuthError> {
    let doc = read_document(&auth_file)?;
    if let Some(tok) = pat_from_document(&doc, &auth_file)? {
        return chatgpt_access_token(tok);
    }
    let creds = StoredCredentials::from_document(&doc, &auth_file)?;
    let inner = Arc::new(ManagedAuthInner {
        auth_file,
        explicit,
        issuer: Arc::from(AUTH_ISSUER),
        client: auth_client()?,
        state: Swap::from_pointee(ManagedState::new(creds, doc, 0)),
        refreshing: SingleFlight::default(),
    });
    Ok(OpenAiAuth::managed_chatgpt(Arc::new(ManagedChatGptAuth(
        inner,
    ))))
}

pub fn chatgpt_access_token(
    access_token: impl Into<Arc<str>>,
) -> Result<OpenAiAuth, ChatGptAuthError> {
    let access_token = access_token.into();
    validate_pat(&access_token)?;
    Ok(OpenAiAuth::managed_chatgpt(Arc::new(
        PersonalAccessTokenAuth {
            access_token,
            client: auth_client()?,
            whoami_endpoint: Arc::from(whoami_endpoint()),
            status: nanocode_sync::OnceCell::new(),
        },
    )))
}

pub async fn resolve_chatgpt_auth_status(
    auth_file: impl AsRef<Path>,
) -> Result<ChatGptAuthStatus, ChatGptAuthError> {
    let path = auth_file.as_ref();
    let doc = run_blocking(path.to_path_buf(), read_document).await?;
    if let Some(tok) = pat_from_document(&doc, path)? {
        return hydrate_pat(&auth_client()?, &whoami_endpoint(), &tok).await;
    }
    let creds = StoredCredentials::from_document(&doc, path)?;
    creds.validate(path)?;
    Ok(creds.status())
}

pub fn chatgpt_auth_status(
    auth_file: impl AsRef<Path>,
) -> Result<ChatGptAuthStatus, ChatGptAuthError> {
    let path = auth_file.as_ref();
    let (creds, _) = read_stored_auth(path, false)?;
    creds.validate(path)?;
    Ok(creds.status())
}

pub fn logout_chatgpt(auth_file: impl AsRef<Path>) -> Result<bool, ChatGptAuthError> {
    let path = auth_file.as_ref();
    if !path.try_exists().map_err(|e| storage_err(path, e))? {
        return Ok(false);
    }
    open_auth_lock_file(path)?
        .try_lock()
        .map_err(|e| storage_err(path, e.into()))?;
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(storage_err(path, err)),
    }
}

#[derive(Clone)]
struct StoredCredentials {
    id_token: String,
    access_token: String,
    refresh_token: Option<String>,
    account_id: String,
    email: Option<String>,
    plan: Option<String>,
    fedramp: bool,
}

impl StoredCredentials {
    fn from_tokens(tokens: OAuthTokens) -> Result<Self, ChatGptAuthError> {
        let id_token = tokens
            .id_token
            .ok_or_else(|| exchange_err("missing field 'id_token'"))?;
        let access_token = tokens
            .access_token
            .ok_or_else(|| exchange_err("missing field 'access_token'"))?;
        let refresh_token = tokens
            .refresh_token
            .ok_or_else(|| exchange_err("missing field 'refresh_token'"))?;
        let claims = decode_id_claims(&id_token).map_err(ChatGptAuthError::InvalidToken)?;
        let account_id = claims.account_id.ok_or_else(|| {
            ChatGptAuthError::InvalidToken("ID token has no ChatGPT account ID".into())
        })?;
        Ok(Self {
            id_token,
            access_token,
            refresh_token: Some(refresh_token),
            account_id,
            email: claims.email,
            plan: claims.plan,
            fedramp: claims.fedramp.unwrap_or(false),
        })
    }

    fn from_document(doc: &CodexAuthDocument, path: &Path) -> Result<Self, ChatGptAuthError> {
        let tokens = doc
            .tokens
            .as_ref()
            .ok_or_else(|| invalid_store(path, "auth.json has no ChatGPT tokens"))?;
        let refresh_token = match (doc.auth_mode.as_deref(), tokens.refresh_token.as_deref()) {
            (None | Some("chatgpt"), Some(t)) => Some(t.to_owned()),
            (Some("chatgptAuthTokens"), None) => None,
            (Some("chatgptAuthTokens"), Some(""))
                if !crate::sim::mutated(crate::sim::Mutation::HostTokensEmptyRefreshRejected) =>
            {
                None
            }
            (None, None)
                if crate::sim::mutated(crate::sim::Mutation::MissingRefreshSelectsHostTokens) =>
            {
                None
            }
            _ => {
                return Err(invalid_store(
                    path,
                    "ChatGPT login mode and credentials do not match",
                ));
            }
        };
        let claims = decode_id_claims(&tokens.id_token).map_err(ChatGptAuthError::InvalidToken)?;
        if refresh_token.is_none()
            && let (Some(sel), Some(claimed)) = (&tokens.account_id, &claims.account_id)
            && sel != claimed
            && !crate::sim::mutated(crate::sim::Mutation::HostTokenAccountIgnored)
        {
            return Err(invalid_store(
                path,
                "host account ID disagrees with the ChatGPT ID token",
            ));
        }
        let account_id = tokens
            .account_id
            .clone()
            .or(claims.account_id)
            .ok_or_else(|| invalid_store(path, "auth.json has no ChatGPT account ID"))?;
        let creds = Self {
            id_token: tokens.id_token.clone(),
            access_token: tokens.access_token.clone(),
            refresh_token,
            account_id,
            email: claims.email,
            plan: claims.plan,
            fedramp: claims.fedramp.unwrap_or(false),
        };
        creds.validate(path)?;
        Ok(creds)
    }

    fn validate(&self, path: &Path) -> Result<(), ChatGptAuthError> {
        if self.access_token.trim().is_empty()
            || self
                .refresh_token
                .as_deref()
                .is_some_and(|t| t.trim().is_empty())
            || self.account_id.trim().is_empty()
        {
            return Err(invalid_store(path, "required credential field is empty"));
        }
        Ok(())
    }

    fn status(&self) -> ChatGptAuthStatus {
        ChatGptAuthStatus {
            account_id: self.account_id.clone(),
            email: self.email.clone(),
            plan: self.plan.clone(),
            fedramp: self.fedramp,
        }
    }
}

#[derive(Clone, Default, Deserialize, PartialEq, Serialize)]
struct CodexAuthDocument {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auth_mode: Option<String>,
    #[serde(rename = "OPENAI_API_KEY", default)]
    openai_api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tokens: Option<CodexTokenData>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_refresh: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    personal_access_token: Option<String>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
struct CodexTokenData {
    id_token: String,
    access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account_id: Option<String>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

struct ManagedChatGptAuth(Arc<ManagedAuthInner>);

struct ManagedAuthInner {
    auth_file: PathBuf,
    explicit: bool,
    issuer: Arc<str>,
    client: nanocode_http::Client,
    state: Swap<ManagedState>,
    refreshing: SingleFlight<Result<(), OpenAiAuthError>>,
}

#[derive(Clone)]
struct ManagedState {
    credentials: StoredCredentials,
    auth_record: CodexAuthDocument,
    snapshot: OpenAiAuthSnapshot,
    expires_at: Option<i64>,
    permanent_failure: Option<Arc<str>>,
}

impl ManagedState {
    fn new(credentials: StoredCredentials, auth_record: CodexAuthDocument, revision: u64) -> Self {
        let snapshot = chatgpt_snapshot(
            &credentials.access_token,
            &credentials.account_id,
            credentials.fedramp,
            revision,
        );
        Self {
            expires_at: jwt_expiration(&credentials.access_token),
            credentials,
            auth_record,
            snapshot,
            permanent_failure: None,
        }
    }

    fn next(&self, credentials: StoredCredentials, auth_record: CodexAuthDocument) -> Self {
        Self::new(
            credentials,
            auth_record,
            self.snapshot.revision().wrapping_add(1),
        )
    }

    fn needs_refresh(&self) -> bool {
        let margin = if self.credentials.refresh_token.is_some() {
            REFRESH_EARLY_SECONDS
        } else {
            0
        };
        self.permanent_failure.is_some()
            || self
                .expires_at
                .is_some_and(|exp| exp <= unix_now() + margin)
    }

    fn checked_snapshot(&self) -> Result<OpenAiAuthSnapshot, OpenAiAuthError> {
        if self.credentials.refresh_token.is_none() && self.needs_refresh() {
            return Err(login_required(EXTERNAL_LOGIN_REQUIRED));
        }
        match &self.permanent_failure {
            Some(detail) => Err(login_required(Arc::clone(detail))),
            None => Ok(self.snapshot.clone()),
        }
    }
}

#[derive(Deserialize)]
struct PersonalAccessTokenMetadata {
    #[serde(default)]
    email: Option<String>,
    #[serde(rename = "chatgpt_user_id")]
    _chatgpt_user_id: String,
    chatgpt_account_id: String,
    chatgpt_plan_type: String,
    chatgpt_account_is_fedramp: bool,
}

struct PersonalAccessTokenAuth {
    access_token: Arc<str>,
    client: nanocode_http::Client,
    whoami_endpoint: Arc<str>,
    status: nanocode_sync::OnceCell<ChatGptAuthStatus>,
}

impl OpenAiAuthSource for PersonalAccessTokenAuth {
    fn validate(&self) -> Result<(), OpenAiAuthError> {
        validate_pat(&self.access_token).map_err(unavailable)
    }

    fn snapshot(&self) -> OpenAiAuthFuture<'_, Result<OpenAiAuthSnapshot, OpenAiAuthError>> {
        Box::pin(async move {
            let status = self
                .status
                .get_or_try_init(|| async {
                    hydrate_pat(&self.client, &self.whoami_endpoint, &self.access_token)
                        .await
                        .map_err(unavailable)
                })
                .await?;
            Ok(OpenAiAuthSnapshot::new(
                OpenAiAuthMode::ChatGpt,
                Arc::clone(&self.access_token),
                Some(Arc::<str>::from(status.account_id.as_str())),
                status.fedramp,
                0,
            ))
        })
    }

    fn recover_unauthorized(
        &self,
        _rejected: &OpenAiAuthSnapshot,
    ) -> OpenAiAuthFuture<'_, Result<(), OpenAiAuthError>> {
        Box::pin(std::future::ready(Err(login_required(
            "persistent access token was rejected and cannot be refreshed",
        ))))
    }
}

fn validate_pat(tok: &str) -> Result<(), ChatGptAuthError> {
    if tok.trim().is_empty() {
        Err(ChatGptAuthError::InvalidToken(
            "persistent access token is empty".into(),
        ))
    } else if !tok.starts_with("at-") {
        Err(ChatGptAuthError::InvalidToken(
            "persistent access token must start with `at-`".into(),
        ))
    } else {
        Ok(())
    }
}

fn pat_from_document(
    doc: &CodexAuthDocument,
    path: &Path,
) -> Result<Option<Arc<str>>, ChatGptAuthError> {
    let selected = match doc.auth_mode.as_deref() {
        Some("personalAccessToken") => true,
        Some(_) => false,
        None => doc.personal_access_token.is_some(),
    };
    if !selected {
        return Ok(None);
    }
    let tok = doc
        .personal_access_token
        .as_deref()
        .ok_or_else(|| invalid_store(path, "auth.json has no personal access token"))?;
    validate_pat(tok).map_err(|e| invalid_store(path, e))?;
    Ok(Some(Arc::from(tok)))
}

async fn hydrate_pat(
    client: &nanocode_http::Client,
    endpoint: &str,
    access_token: &str,
) -> Result<ChatGptAuthStatus, ChatGptAuthError> {
    let res = client
        .get(endpoint)
        .bearer_auth(access_token)
        .send()
        .await
        .map(nanocode_http::decode_flate_response)
        .map_err(metadata_err)?;
    let status = res.status();
    if !status.is_success() {
        return Err(metadata_err(format!(
            "authorization service returned HTTP {status}"
        )));
    }
    let meta: PersonalAccessTokenMetadata = res.json().await.map_err(metadata_err)?;
    if meta.chatgpt_account_id.trim().is_empty() {
        return Err(metadata_err(
            "authorization service returned an empty ChatGPT account ID",
        ));
    }
    Ok(ChatGptAuthStatus {
        account_id: meta.chatgpt_account_id,
        email: meta.email,
        plan: Some(meta.chatgpt_plan_type),
        fedramp: meta.chatgpt_account_is_fedramp,
    })
}

fn whoami_endpoint() -> String {
    let base = std::env::var(AUTH_API_BASE_URL_ENV)
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| AUTH_API_BASE_URL.to_owned());
    format!("{base}{WHOAMI_PATH}")
}

impl ManagedChatGptAuth {
    async fn refresh_if_current(&self, rejected_revision: u64) -> Result<(), OpenAiAuthError> {
        if self.0.state.load().snapshot.revision() != rejected_revision {
            return Ok(());
        }
        let inner = Arc::clone(&self.0);
        self.0
            .refreshing
            .run(|| async move {
                nanocode_platform::spawn_task(
                    inner
                        .refresh_if_current(rejected_revision)
                        .in_current_span(),
                )
                .await
                .map_err(unavailable)?
            })
            .await
    }
}

impl ManagedAuthInner {
    async fn refresh_if_current(
        self: Arc<Self>,
        rejected_revision: u64,
    ) -> Result<(), OpenAiAuthError> {
        let state = self.state.load_full();
        if state.snapshot.revision() != rejected_revision {
            return Ok(());
        }
        if state.credentials.refresh_token.is_none() {
            self.record_permanent_failure(&state, Arc::from(EXTERNAL_LOGIN_REQUIRED));
            if self.reload_if_changed(self.read_stored().await?)? {
                return Ok(());
            }
            return Err(login_required(EXTERNAL_LOGIN_REQUIRED));
        }
        let claim_path = suffixed_path(&self.auth_file, ".nanocode-refresh");
        let claim = nanocode_home::claim::Claim::new(claim_path.clone(), REFRESH_CLAIM_LIFETIME);
        let started = nanocode_platform::now();
        loop {
            match claim
                .take()
                .await
                .map_err(|e| unavailable(storage_err(&claim_path, e)))?
            {
                Claimed::Won(rev) => {
                    let res = self.refresh_claimed().await;
                    if let Err(error) = claim.release(rev).await {
                        nanocode_trace::warn!(
                            target: "nanocode_codex",
                            %error,
                            "ChatGPT refresh claim release failed; it lapses at its expiry"
                        );
                    }
                    return res;
                }
                Claimed::Busy => {
                    if self.reload_if_changed(self.read_stored().await?)? {
                        return Ok(());
                    }
                    if nanocode_platform::elapsed(started) >= REFRESH_CLAIM_LIFETIME {
                        return Err(refresh_err(
                            "another process held the ChatGPT refresh claim past its lifetime",
                        ));
                    }
                    nanocode_platform::sleep(REFRESH_CLAIM_POLL).await;
                }
            }
        }
    }

    async fn read_stored(&self) -> Result<(StoredCredentials, CodexAuthDocument), OpenAiAuthError> {
        let explicit = self.explicit;
        run_blocking(self.auth_file.clone(), move |p| {
            read_stored_auth(p, explicit)
        })
        .await
        .map_err(unavailable)
    }

    async fn refresh_claimed(&self) -> Result<(), OpenAiAuthError> {
        if self.reload_if_changed(self.read_stored().await?)? {
            return Ok(());
        }
        let attempted = self.state.load_full();
        attempted.checked_snapshot()?;
        let refresh_tok = attempted
            .credentials
            .refresh_token
            .as_deref()
            .ok_or_else(|| login_required(EXTERNAL_LOGIN_REQUIRED))?;
        let res = self
            .client
            .post(token_endpoint(&self.issuer))
            .json(&refresh_request(refresh_tok))
            .send()
            .await
            .map(nanocode_http::decode_flate_response)
            .map_err(refresh_err)?;
        let status = res.status();
        let body = res.bytes().await.map_err(refresh_err)?;
        if !status.is_success() {
            let code = refresh_error_code(&body, true);
            let permanent = is_permanent_refresh_error(status.as_u16(), code.as_deref());
            let detail: Arc<str> =
                Arc::from(code.unwrap_or_else(|| format!("token endpoint returned HTTP {status}")));
            if permanent {
                if self.reload_if_changed(self.read_stored().await?)? {
                    return Ok(());
                }
                if self.record_permanent_failure(&attempted, Arc::clone(&detail)) {
                    return Err(login_required(detail));
                }
                return Ok(());
            }
            return Err(OpenAiAuthError::Refresh(detail));
        }
        let refreshed: OAuthTokens = serde_json::from_slice(&body).map_err(refresh_err)?;
        if self.reload_if_changed(self.read_stored().await?)? {
            return Ok(());
        }
        let current = self.state.load_full();
        let mut next = current.credentials.clone();
        if let Some(tok) = refreshed.access_token {
            next.access_token = tok;
        }
        if let Some(tok) = refreshed.refresh_token {
            next.refresh_token = Some(tok);
        }
        if let Some(id_tok) = refreshed.id_token {
            let claims = decode_id_claims(&id_tok).map_err(refresh_err)?;
            if claims
                .account_id
                .as_deref()
                .is_some_and(|id| id != next.account_id)
            {
                return Err(OpenAiAuthError::AccountChanged);
            }
            next.id_token = id_tok;
            next.email = claims.email;
            next.plan = claims.plan;
            next.fedramp = claims.fedramp.unwrap_or(false);
        }
        let (saved, expected, explicit) =
            (next.clone(), current.auth_record.clone(), self.explicit);
        let committed = run_blocking(self.auth_file.clone(), move |path| {
            let _lock = lock_auth_file(path)?;
            let stored = read_stored_auth(path, explicit)?;
            if stored.1 != expected {
                return Ok(Err(stored));
            }
            write_store(path, &saved).map(Ok)
        })
        .await
        .map_err(unavailable)?;
        match committed {
            Err(stored) => self.reload_if_changed(stored).map(drop),
            Ok(record) => {
                self.state.store(Arc::new(current.next(next, record)));
                Ok(())
            }
        }
    }

    fn reload_if_changed(
        &self,
        (stored, record): (StoredCredentials, CodexAuthDocument),
    ) -> Result<bool, OpenAiAuthError> {
        let state = self.state.load_full();
        if stored.account_id != state.credentials.account_id {
            return Err(OpenAiAuthError::AccountChanged);
        }
        if stored.refresh_token.is_some() != state.credentials.refresh_token.is_some() {
            return Err(login_required("ChatGPT login mode changed"));
        }
        if stored.refresh_token.is_none() {
            if (stored.access_token == state.credentials.access_token
                || jwt_expiration(&stored.access_token).is_some_and(|exp| exp <= unix_now()))
                && !crate::sim::mutated(crate::sim::Mutation::HostTokenReloadUnchecked)
            {
                return Ok(false);
            }
        } else if record == state.auth_record {
            return Ok(false);
        }
        self.state.store(Arc::new(state.next(stored, record)));
        Ok(true)
    }

    fn record_permanent_failure(&self, attempted: &ManagedState, detail: Arc<str>) -> bool {
        let state = self.state.load_full();
        if state.auth_record != attempted.auth_record {
            return false;
        }
        let mut failed = ManagedState::clone(&state);
        failed.permanent_failure = Some(detail);
        self.state.store(Arc::new(failed));
        true
    }
}

impl OpenAiAuthSource for ManagedChatGptAuth {
    fn validate(&self) -> Result<(), OpenAiAuthError> {
        if crate::sim::mutated(crate::sim::Mutation::ExpiredHostTokenSelected) {
            return Ok(());
        }
        self.0.state.load().checked_snapshot().map(drop)
    }

    fn snapshot(&self) -> OpenAiAuthFuture<'_, Result<OpenAiAuthSnapshot, OpenAiAuthError>> {
        Box::pin(async move {
            let state = self.0.state.load();
            if !state.needs_refresh() {
                return Ok(state.snapshot.clone());
            }
            let rev = state.snapshot.revision();
            if let Err(error) = self.refresh_if_current(rev).await {
                nanocode_trace::warn!(error = %error, "proactive ChatGPT token refresh failed");
            }
            self.0.state.load().checked_snapshot()
        })
    }

    fn recover_unauthorized(
        &self,
        rejected: &OpenAiAuthSnapshot,
    ) -> OpenAiAuthFuture<'_, Result<(), OpenAiAuthError>> {
        let (mode, rev) = (rejected.mode(), rejected.revision());
        Box::pin(async move {
            if mode != OpenAiAuthMode::ChatGpt {
                return Err(login_required("authorization mode changed"));
            }
            self.refresh_if_current(rev).await
        })
    }
}

fn rfc3339_utc(ts: i64) -> String {
    let (days, secs) = (ts.div_euclid(86_400), ts.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        secs / 3_600,
        (secs % 3_600) / 60,
        secs % 60
    )
}

fn read_stored_auth(
    path: &Path,
    explicit: bool,
) -> Result<(StoredCredentials, CodexAuthDocument), ChatGptAuthError> {
    if explicit
        && !crate::sim::mutated(crate::sim::Mutation::LoginReloadSymlinkFollowed)
        && (path.is_symlink() || path.parent().is_some_and(Path::is_symlink))
    {
        return Err(invalid_store(
            path,
            "use the directory containing the original ChatGPT login files",
        ));
    }
    let doc = read_document(path)?;
    Ok((StoredCredentials::from_document(&doc, path)?, doc))
}

fn read_document(path: &Path) -> Result<CodexAuthDocument, ChatGptAuthError> {
    let bytes = std::fs::read(path).map_err(|e| storage_err(path, e))?;
    serde_json::from_slice(&bytes).map_err(|e| invalid_store(path, e))
}

async fn run_blocking<T: Send + 'static>(
    path: PathBuf,
    task: impl FnOnce(&Path) -> Result<T, ChatGptAuthError> + Send + 'static,
) -> Result<T, ChatGptAuthError> {
    let task_path = path.clone();
    nanocode_platform::spawn_blocking(move || task(&task_path))
        .await
        .map_err(|e| storage_err(&path, io::Error::other(e)))?
}

fn suffixed_path(path: &Path, suffix: &str) -> PathBuf {
    let mut out = path.as_os_str().to_os_string();
    out.push(suffix);
    PathBuf::from(out)
}

fn ensure_parent(path: &Path) -> Result<(), ChatGptAuthError> {
    let parent = path.parent().ok_or_else(|| {
        storage_err(
            path,
            io::Error::new(ErrorKind::InvalidInput, "auth file has no parent directory"),
        )
    })?;
    std::fs::create_dir_all(parent).map_err(|e| storage_err(parent, e))
}

fn open_private(path: &Path, create_new: bool) -> Result<File, ChatGptAuthError> {
    let mut opts = OpenOptions::new();
    if create_new {
        opts.create_new(true).write(true);
    } else {
        opts.create(true).truncate(false).read(true).write(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path).map_err(|e| storage_err(path, e))
}

fn open_auth_lock_file(path: &Path) -> Result<File, ChatGptAuthError> {
    ensure_parent(path)?;
    open_private(&suffixed_path(path, ".lock"), false)
}

fn lock_auth_file(path: &Path) -> Result<File, ChatGptAuthError> {
    let file = open_auth_lock_file(path)?;
    let started = nanocode_platform::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock)
                if nanocode_platform::elapsed(started) < COMMIT_LOCK_TIMEOUT =>
            {
                std::thread::sleep(COMMIT_LOCK_RETRY);
            }
            Err(TryLockError::WouldBlock) => {
                return Err(storage_err(
                    path,
                    io::Error::new(
                        ErrorKind::TimedOut,
                        "the Codex credential commit lock stayed held past its deadline",
                    ),
                ));
            }
            Err(TryLockError::Error(e)) => return Err(storage_err(path, e)),
        }
    }
}

fn write_store(
    path: &Path,
    creds: &StoredCredentials,
) -> Result<CodexAuthDocument, ChatGptAuthError> {
    ensure_parent(path)?;
    let mut doc = match read_document(path) {
        Ok(doc) => doc,
        Err(ChatGptAuthError::Storage { source, .. }) if source.kind() == ErrorKind::NotFound => {
            CodexAuthDocument::default()
        }
        Err(err) => return Err(err),
    };
    let extra = doc.tokens.take().map_or_else(BTreeMap::new, |t| t.extra);
    doc.auth_mode = Some("chatgpt".into());
    doc.tokens = Some(CodexTokenData {
        id_token: creds.id_token.clone(),
        access_token: creds.access_token.clone(),
        refresh_token: creds.refresh_token.clone(),
        account_id: Some(creds.account_id.clone()),
        extra,
    });
    doc.last_refresh = Some(rfc3339_utc(unix_now()));

    let tmp = path.with_extension(format!("json.{}.tmp", random_urlsafe()?));
    let bytes = serde_json::to_vec_pretty(&doc).map_err(|e| invalid_store(path, e))?;
    let mut file = open_private(&tmp, true)?;
    if let Err(err) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(storage_err(&tmp, err));
    }
    drop(file);
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(storage_err(path, err));
    }
    Ok(doc)
}

fn auth_client() -> Result<nanocode_http::Client, ChatGptAuthError> {
    crate::client::transport::install_default_rustls_crypto_provider();
    nanocode_http::Client::builder()
        .timeout(AUTH_REQUEST_TIMEOUT)
        .default_headers(nanocode_http::accept_encoding(
            nanocode_http::header::HeaderMap::new(),
        ))
        .build()
        .map_err(exchange_err)
}

async fn receive_callback(
    listener: &TcpListener,
) -> Result<(String, nanocode_executor::TcpStream), ChatGptAuthError> {
    let (mut stream, _) = listener.accept().await.map_err(rejected)?;
    let mut bytes = Vec::with_capacity(2048);
    loop {
        let read = stream.read_buf(&mut bytes).await.map_err(rejected)?;
        if read == 0 || bytes.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if bytes.len() > 16 * 1024 {
            return Err(rejected("OAuth callback request was too large"));
        }
    }
    let req = std::str::from_utf8(&bytes).map_err(rejected)?;
    let target = req
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .filter(|t| t.starts_with(CALLBACK_PATH))
        .ok_or_else(|| rejected("invalid callback request"))?;
    Ok((target.to_owned(), stream))
}

async fn exchange_code(
    client: &nanocode_http::Client,
    issuer: &str,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
) -> Result<StoredCredentials, ChatGptAuthError> {
    let body = form_encode(&[
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("client_id", OAUTH_CLIENT_ID),
        ("code_verifier", code_verifier),
    ]);
    let res = client
        .post(token_endpoint(issuer))
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .map(nanocode_http::decode_flate_response)
        .map_err(exchange_err)?;
    let status = res.status();
    let bytes = res.bytes().await.map_err(exchange_err)?;
    if !status.is_success() {
        let code = refresh_error_code(&bytes, true)
            .unwrap_or_else(|| format!("token endpoint returned HTTP {status}"));
        return Err(ChatGptAuthError::TokenExchange(code));
    }
    let tokens: OAuthTokens = serde_json::from_slice(&bytes).map_err(exchange_err)?;
    StoredCredentials::from_tokens(tokens)
}

fn random_urlsafe() -> Result<String, ChatGptAuthError> {
    let mut bytes = [0_u8; 32];
    nanocode_platform::fill_random(&mut bytes).map_err(rejected)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}
