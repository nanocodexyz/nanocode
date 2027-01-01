use std::{
    fmt,
    future::{Future, ready},
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use nanocode_credential_pool::{Credential, CredentialFuture, Pool};

#[cfg(not(target_family = "wasm"))]
mod chatgpt;
mod oauth;
mod subscription;

#[cfg(not(target_family = "wasm"))]
pub use chatgpt::{
    ChatGptAuthError, ChatGptAuthStatus, ChatGptLogin, chatgpt_access_token, chatgpt_auth_status,
    load_chatgpt_auth, logout_chatgpt, resolve_chatgpt_auth_status,
};
pub use subscription::{
    ChatGptCredential, ChatGptCredentialSeed, ChatGptLoginStatus, ChatGptSubscription,
    ChatGptSubscriptionError, ChatGptSubscriptionHost, SubscriptionCommit, SubscriptionFuture,
    SubscriptionHostError, SubscriptionHttpRequest, SubscriptionHttpResponse,
    SubscriptionStoreValue,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OpenAiAuthMode {
    ApiKey,
    ChatGpt,
}

impl OpenAiAuthMode {
    #[must_use]
    pub const fn supports_stored_responses(self) -> bool {
        matches!(self, Self::ApiKey)
    }

    #[must_use]
    pub const fn default_api_base_url(self) -> &'static str {
        match self {
            Self::ApiKey => "https://api.openai.com/v1",
            Self::ChatGpt => "https://chatgpt.com/backend-api/codex",
        }
    }

    #[must_use]
    pub const fn default_websocket_url(self) -> &'static str {
        match self {
            Self::ApiKey => "wss://api.openai.com/v1/responses",
            Self::ChatGpt => "wss://chatgpt.com/backend-api/codex/responses",
        }
    }
}

#[derive(Clone)]
pub struct OpenAiAuthSnapshot {
    mode: OpenAiAuthMode,
    bearer: Arc<str>,
    account_id: Option<Arc<str>>,
    fedramp: bool,
    revision: u64,
}

impl OpenAiAuthSnapshot {
    #[doc(hidden)]
    #[must_use]
    pub fn new(
        mode: OpenAiAuthMode,
        bearer: impl Into<Arc<str>>,
        account_id: Option<impl Into<Arc<str>>>,
        fedramp: bool,
        revision: u64,
    ) -> Self {
        Self {
            mode,
            bearer: bearer.into(),
            account_id: account_id.map(Into::into),
            fedramp,
            revision,
        }
    }

    #[must_use]
    pub const fn mode(&self) -> OpenAiAuthMode {
        self.mode
    }

    #[doc(hidden)]
    #[must_use]
    pub fn bearer(&self) -> &str {
        &self.bearer
    }

    pub(crate) const fn shared_bearer(&self) -> &Arc<str> {
        &self.bearer
    }

    #[must_use]
    pub fn sends_bearer(&self) -> bool {
        !self.bearer.is_empty()
    }

    #[must_use]
    pub fn account_id(&self) -> Option<&str> {
        self.account_id.as_deref()
    }

    #[must_use]
    pub const fn is_fedramp(&self) -> bool {
        self.fedramp
    }

    #[doc(hidden)]
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }
}

impl fmt::Debug for OpenAiAuthSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiAuthSnapshot")
            .field("mode", &self.mode)
            .field("bearer", &"[redacted]")
            .field("account_id", &self.account_id)
            .field("fedramp", &self.fedramp)
            .field("revision", &self.revision)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub enum OpenAiAuthError {
    Empty,
    Unavailable(Arc<str>),
    AccountChanged,
    LoginRequired(Arc<str>),
    Refresh(Arc<str>),
}

impl fmt::Display for OpenAiAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("OpenAI credentials are empty"),
            Self::Unavailable(v) => write!(f, "OpenAI credentials are unavailable: {v}"),
            Self::AccountChanged => {
                f.write_str("the stored ChatGPT account changed while the agent was active")
            }
            Self::LoginRequired(v) => {
                write!(
                    f,
                    "ChatGPT authorization must be refreshed by logging in again: {v}"
                )
            }
            Self::Refresh(v) => write!(f, "failed to refresh ChatGPT authorization: {v}"),
        }
    }
}

impl std::error::Error for OpenAiAuthError {}

pub(super) fn unavailable(e: impl fmt::Display) -> OpenAiAuthError {
    OpenAiAuthError::Unavailable(Arc::from(e.to_string()))
}

pub(super) fn login_required(msg: impl Into<Arc<str>>) -> OpenAiAuthError {
    OpenAiAuthError::LoginRequired(msg.into())
}

#[cfg(not(target_family = "wasm"))]
pub(super) fn refresh_err(e: impl fmt::Display) -> OpenAiAuthError {
    OpenAiAuthError::Refresh(Arc::from(e.to_string()))
}

#[cfg(not(target_family = "wasm"))]
pub type OpenAiAuthFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
#[cfg(target_family = "wasm")]
pub type OpenAiAuthFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

#[doc(hidden)]
pub trait OpenAiAuthSource: Send + Sync {
    fn validate(&self) -> Result<(), OpenAiAuthError>;
    fn snapshot(&self) -> OpenAiAuthFuture<'_, Result<OpenAiAuthSnapshot, OpenAiAuthError>>;
    fn recover_unauthorized(
        &self,
        rejected: &OpenAiAuthSnapshot,
    ) -> OpenAiAuthFuture<'_, Result<(), OpenAiAuthError>>;
    fn recover_throttled(
        &self,
        _rejected: &OpenAiAuthSnapshot,
        _wait: Option<Duration>,
    ) -> OpenAiAuthFuture<'_, Result<bool, OpenAiAuthError>> {
        Box::pin(ready(Ok(false)))
    }
}

#[derive(Clone)]
pub struct OpenAiAuth {
    mode: OpenAiAuthMode,
    source: Arc<dyn OpenAiAuthSource>,
    gateway_managed: bool,
}

impl OpenAiAuth {
    fn new(mode: OpenAiAuthMode, source: Arc<dyn OpenAiAuthSource>, gateway_managed: bool) -> Self {
        Self {
            mode,
            source,
            gateway_managed,
        }
    }

    #[must_use]
    pub fn api_key(api_key: impl Into<Arc<str>>) -> Self {
        Self::new(
            OpenAiAuthMode::ApiKey,
            Arc::new(ApiKeyAuth(api_key.into())),
            false,
        )
    }

    #[doc(hidden)]
    #[must_use]
    pub fn managed_api_key(source: Arc<dyn OpenAiAuthSource>) -> Self {
        Self::new(OpenAiAuthMode::ApiKey, source, false)
    }

    #[must_use]
    pub fn gateway_managed() -> Self {
        Self::new(
            OpenAiAuthMode::ApiKey,
            Arc::new(GatewayManagedAuth(OpenAiAuthMode::ApiKey)),
            true,
        )
    }

    #[must_use]
    pub fn host_managed_chatgpt() -> Self {
        Self::new(
            OpenAiAuthMode::ChatGpt,
            Arc::new(GatewayManagedAuth(OpenAiAuthMode::ChatGpt)),
            true,
        )
    }

    #[must_use]
    pub const fn is_gateway_managed(&self) -> bool {
        self.gateway_managed
    }

    #[cfg(not(target_family = "wasm"))]
    #[must_use]
    pub fn chatgpt() -> Self {
        Self::managed_chatgpt(Arc::new(ChatGptHomeAuth::default()))
    }

    #[cfg(not(target_family = "wasm"))]
    #[must_use]
    pub fn chatgpt_in(path: impl Into<std::path::PathBuf>) -> Self {
        Self::managed_chatgpt(Arc::new(ChatGptHomeAuth {
            home: Some(path.into()),
            ..ChatGptHomeAuth::default()
        }))
    }

    #[doc(hidden)]
    #[must_use]
    pub fn managed_chatgpt(source: Arc<dyn OpenAiAuthSource>) -> Self {
        Self::new(OpenAiAuthMode::ChatGpt, source, false)
    }

    #[must_use]
    pub const fn mode(&self) -> OpenAiAuthMode {
        self.mode
    }

    pub fn validate(&self) -> Result<(), OpenAiAuthError> {
        self.source.validate()
    }

    pub async fn snapshot(&self) -> Result<OpenAiAuthSnapshot, OpenAiAuthError> {
        self.source.snapshot().await
    }

    pub async fn recover_unauthorized(
        &self,
        rejected: &OpenAiAuthSnapshot,
    ) -> Result<(), OpenAiAuthError> {
        self.source.recover_unauthorized(rejected).await
    }

    pub async fn recover_throttled(
        &self,
        rejected: &OpenAiAuthSnapshot,
        wait: Option<Duration>,
    ) -> Result<bool, OpenAiAuthError> {
        self.source.recover_throttled(rejected, wait).await
    }

    pub fn pool(members: Vec<Self>, cooldown: Duration) -> Result<Self, OpenAiAuthError> {
        let Some(mode) = members.first().map(Self::mode) else {
            return Err(unavailable(nanocode_credential_pool::EmptyPool));
        };
        if members.iter().any(|m| m.mode != mode) {
            return Err(unavailable(
                "a credential pool cannot mix API keys and ChatGPT logins",
            ));
        }
        if members.iter().any(Self::is_gateway_managed) {
            return Err(unavailable(
                "a credential pool cannot hold gateway-managed credentials",
            ));
        }
        let pool = Pool::new(members.into_iter().map(PoolMember).collect(), cooldown)
            .map_err(unavailable)?;
        Ok(Self::new(mode, Arc::new(OpenAiAuthPool(pool)), false))
    }
}

impl fmt::Debug for OpenAiAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiAuth")
            .field("mode", &self.mode)
            .field("gateway_managed", &self.gateway_managed)
            .finish_non_exhaustive()
    }
}

impl From<String> for OpenAiAuth {
    fn from(api_key: String) -> Self {
        Self::api_key(api_key)
    }
}

impl From<&str> for OpenAiAuth {
    fn from(api_key: &str) -> Self {
        Self::api_key(api_key.to_owned())
    }
}

struct PoolMember(OpenAiAuth);

impl Credential for PoolMember {
    type Issued = OpenAiAuthSnapshot;
    type Error = OpenAiAuthError;

    fn issue(&self) -> CredentialFuture<'_, Result<OpenAiAuthSnapshot, OpenAiAuthError>> {
        self.0.source.snapshot()
    }

    fn fingerprint(issued: &OpenAiAuthSnapshot) -> Result<&[u8], OpenAiAuthError> {
        if issued.sends_bearer() {
            Ok(issued.bearer().as_bytes())
        } else {
            Err(unavailable("a pooled credential issued no bearer"))
        }
    }

    fn recover_unauthorized<'a>(
        &'a self,
        rejected: &'a OpenAiAuthSnapshot,
    ) -> CredentialFuture<'a, Result<bool, OpenAiAuthError>> {
        Box::pin(async move { self.0.recover_unauthorized(rejected).await.map(|()| true) })
    }
}

struct OpenAiAuthPool(Pool<PoolMember>);

impl OpenAiAuthSource for OpenAiAuthPool {
    fn validate(&self) -> Result<(), OpenAiAuthError> {
        let mut first = None;
        for member in self.0.members() {
            match member.0.validate() {
                Ok(()) => return Ok(()),
                Err(err) => {
                    first.get_or_insert(err);
                }
            }
        }
        first.map_or(Ok(()), Err)
    }

    fn snapshot(&self) -> OpenAiAuthFuture<'_, Result<OpenAiAuthSnapshot, OpenAiAuthError>> {
        Box::pin(async move { self.0.issue().await.map_err(unavailable) })
    }

    fn recover_unauthorized(
        &self,
        rejected: &OpenAiAuthSnapshot,
    ) -> OpenAiAuthFuture<'_, Result<(), OpenAiAuthError>> {
        let rejected = rejected.clone();
        Box::pin(async move {
            self.0
                .recover_unauthorized(&rejected)
                .await?
                .then_some(())
                .ok_or_else(|| login_required("no pooled credential can replace the rejected one"))
        })
    }

    fn recover_throttled(
        &self,
        rejected: &OpenAiAuthSnapshot,
        wait: Option<Duration>,
    ) -> OpenAiAuthFuture<'_, Result<bool, OpenAiAuthError>> {
        Box::pin(ready(Ok(self.0.throttled(rejected, wait))))
    }
}

#[cfg(not(target_family = "wasm"))]
const CHATGPT_AUTH_FILE: &str = "auth.json";
#[cfg(not(target_family = "wasm"))]
const CHATGPT_ACCOUNTS_DIR: &str = "chatgpt-accounts";

#[cfg(not(target_family = "wasm"))]
pub fn chatgpt_auth_file() -> Result<std::path::PathBuf, nanocode_home::HomeError> {
    Ok(nanocode_home::AgentHome::from_env()?
        .nanocode_home()
        .join(CHATGPT_AUTH_FILE))
}

#[cfg(not(target_family = "wasm"))]
pub fn chatgpt_account_file(name: &str) -> std::io::Result<std::path::PathBuf> {
    if !nanocode_credential_pool::is_account_name(name) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "a ChatGPT account name uses only letters, digits, '-' and '_'",
        ));
    }
    Ok(nanocode_home::AgentHome::from_env()
        .map_err(std::io::Error::other)?
        .nanocode_home()
        .join(CHATGPT_ACCOUNTS_DIR)
        .join(format!("{name}.json")))
}

#[cfg(not(target_family = "wasm"))]
fn load_chatgpt_home(home: Option<std::path::PathBuf>) -> Result<OpenAiAuth, OpenAiAuthError> {
    let explicit =
        home.is_some() && !crate::sim::mutated(crate::sim::Mutation::ExplicitLoginSymlinkFollowed);
    let (home, hint) = match home {
        Some(home) => (home, "check the selected ChatGPT credentials directory"),
        None => (
            nanocode_home::AgentHome::from_env()
                .map_err(unavailable)?
                .nanocode_home()
                .to_path_buf(),
            "sign in with /login codex",
        ),
    };
    let (path, dir) = (
        home.join(CHATGPT_AUTH_FILE),
        home.join(CHATGPT_ACCOUNTS_DIR),
    );
    if explicit && (path.is_symlink() || dir.is_symlink()) {
        return Err(unavailable(
            "use the directory containing the original ChatGPT login files",
        ));
    }
    let mut accounts = Vec::new();
    match std::fs::read_dir(&dir) {
        Ok(entries) => {
            for entry in entries {
                let p = entry.map_err(unavailable)?.path();
                if p.extension().is_some_and(|e| e == "json")
                    && let Some(name) = p.file_stem().and_then(|s| s.to_str())
                    && nanocode_credential_pool::is_account_name(name)
                {
                    accounts.push((name.to_owned(), p));
                }
            }
            accounts.sort_unstable();
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(unavailable(err)),
    }
    if explicit && accounts.iter().any(|(_, p)| p.is_symlink()) {
        return Err(unavailable(
            "use original ChatGPT account files instead of symbolic links",
        ));
    }
    let default = chatgpt::load_file(path.clone(), explicit);
    if accounts.is_empty() {
        return default.map_err(|err| login_required(format!("{err}; {hint}")));
    }
    let mut members = Vec::with_capacity(accounts.len() + 1);
    match default {
        Ok(auth) => members.push(auth),
        Err(error) if path.exists() => {
            nanocode_trace::warn!(target: "nanocode_codex", error = %error, "skipping the default ChatGPT login");
        }
        Err(_) => {}
    }
    for (name, p) in accounts {
        match chatgpt::load_file(p, explicit) {
            Ok(auth) => members.push(auth),
            Err(error) => {
                nanocode_trace::warn!(target: "nanocode_codex", account = %name, error = %error, "skipping a ChatGPT account login");
            }
        }
    }
    match members.len() {
        0 => Err(login_required(format!(
            "no ChatGPT login could be loaded; {hint}"
        ))),
        1 => Ok(members.remove(0)),
        _ => OpenAiAuth::pool(members, nanocode_credential_pool::UNHINTED_COOLDOWN),
    }
}

#[cfg(not(target_family = "wasm"))]
#[derive(Default)]
struct ChatGptHomeAuth {
    home: Option<std::path::PathBuf>,
    loaded: nanocode_sync::OnceCell<OpenAiAuth>,
}

#[cfg(not(target_family = "wasm"))]
impl ChatGptHomeAuth {
    async fn load(&self) -> Result<&OpenAiAuth, OpenAiAuthError> {
        self.loaded
            .get_or_try_init(|| async {
                let home = self.home.clone();
                nanocode_platform::spawn_blocking(move || load_chatgpt_home(home))
                    .await
                    .map_err(unavailable)?
            })
            .await
    }
}

#[cfg(not(target_family = "wasm"))]
impl OpenAiAuthSource for ChatGptHomeAuth {
    fn validate(&self) -> Result<(), OpenAiAuthError> {
        Ok(())
    }

    fn snapshot(&self) -> OpenAiAuthFuture<'_, Result<OpenAiAuthSnapshot, OpenAiAuthError>> {
        Box::pin(async move { self.load().await?.snapshot().await })
    }

    fn recover_unauthorized(
        &self,
        rejected: &OpenAiAuthSnapshot,
    ) -> OpenAiAuthFuture<'_, Result<(), OpenAiAuthError>> {
        let rejected = rejected.clone();
        Box::pin(async move { self.load().await?.recover_unauthorized(&rejected).await })
    }

    fn recover_throttled(
        &self,
        rejected: &OpenAiAuthSnapshot,
        wait: Option<Duration>,
    ) -> OpenAiAuthFuture<'_, Result<bool, OpenAiAuthError>> {
        let rejected = rejected.clone();
        Box::pin(async move { self.load().await?.recover_throttled(&rejected, wait).await })
    }
}

struct GatewayManagedAuth(OpenAiAuthMode);

impl OpenAiAuthSource for GatewayManagedAuth {
    fn validate(&self) -> Result<(), OpenAiAuthError> {
        Ok(())
    }

    fn snapshot(&self) -> OpenAiAuthFuture<'_, Result<OpenAiAuthSnapshot, OpenAiAuthError>> {
        Box::pin(ready(Ok(OpenAiAuthSnapshot::new(
            self.0,
            "",
            None::<Arc<str>>,
            false,
            0,
        ))))
    }

    fn recover_unauthorized(
        &self,
        _rejected: &OpenAiAuthSnapshot,
    ) -> OpenAiAuthFuture<'_, Result<(), OpenAiAuthError>> {
        Box::pin(ready(Err(login_required(match self.0 {
            OpenAiAuthMode::ApiKey => "the gateway rejected its configured credentials",
            OpenAiAuthMode::ChatGpt => "the host transport rejected its ChatGPT authorization",
        }))))
    }
}

struct ApiKeyAuth(Arc<str>);

impl fmt::Debug for ApiKeyAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiKeyAuth")
            .field("api_key", &"[REDACTED]")
            .finish()
    }
}

impl OpenAiAuthSource for ApiKeyAuth {
    fn validate(&self) -> Result<(), OpenAiAuthError> {
        if self.0.trim().is_empty() {
            Err(OpenAiAuthError::Empty)
        } else {
            Ok(())
        }
    }

    fn snapshot(&self) -> OpenAiAuthFuture<'_, Result<OpenAiAuthSnapshot, OpenAiAuthError>> {
        let res = self.validate().map(|()| {
            OpenAiAuthSnapshot::new(
                OpenAiAuthMode::ApiKey,
                Arc::clone(&self.0),
                None::<Arc<str>>,
                false,
                0,
            )
        });
        Box::pin(ready(res))
    }

    fn recover_unauthorized(
        &self,
        _rejected: &OpenAiAuthSnapshot,
    ) -> OpenAiAuthFuture<'_, Result<(), OpenAiAuthError>> {
        Box::pin(ready(Err(login_required("the API key was rejected"))))
    }
}
