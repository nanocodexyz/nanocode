use crate::http::{SUBSCRIPTION_BASE_URL, USER_AGENT_SUBSCRIPTION};
use crate::oauth::{
    RefreshLock, acquire_refresh_lock, bearer_header, form_request, jptr, jstr, locate_path, now,
    parse_callback, pkce_auth_url, random_secret, read_private, redact as redact_raw, send_timed,
    write_private,
};
use crate::sim::{Mutation, mutated};
use nanocode_http::Method;
use nanocode_http::header::{HeaderMap, HeaderValue};
use nanocode_http::layer::{BoxFuture, Request, Sender};
use nanocode_sync::{Atom, Signal, SingleFlight, SwapOption};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub const SUBSCRIPTION_REDIRECT_URI: &str = "https://antigravity.google/oauth-callback";
const STATE_FILE: &str = "antigravity-subscription.json";
const CLIENT_ID: &str = "1071006060591-tmhssin2h21lcre235vtolojh4g403ep.apps.googleusercontent.com";
const CLIENT_SECRET: &str = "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";
const AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const SCOPES: &str = "https://www.googleapis.com/auth/cloud-platform https://www.googleapis.com/auth/userinfo.email https://www.googleapis.com/auth/userinfo.profile https://www.googleapis.com/auth/cclog https://www.googleapis.com/auth/experimentsandconfigs https://www.googleapis.com/auth/aicode openid";
const RECHECK_MS: [u64; 5] = [0, 25, 75, 200, 500];
const TIMEOUT: Duration = Duration::from_secs(30);
const RNG_ERR: &str = "could not generate secure Antigravity OAuth randomness";
const CHANGING_ERR: &str =
    "Antigravity credentials kept changing in another session; retry the request";
const STOPPED_ERR: &str = "Antigravity token refresh stopped before returning a result";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionCredentials {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: u64,
    pub project: String,
}

impl fmt::Debug for SubscriptionCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubscriptionCredentials")
            .field("project", &self.project)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

impl SubscriptionCredentials {
    fn validate(&self) -> Result<(), String> {
        if self.access_token.trim().is_empty()
            || self.refresh_token.trim().is_empty()
            || self.expires_at == 0
        {
            return Err(
                "Antigravity subscription credentials are incomplete; sign in again".into(),
            );
        }
        Ok(())
    }

    fn fresh(&self) -> bool {
        self.expires_at.saturating_sub(now()) > 60
    }
    fn adoptable(&self, rejected: Option<&str>) -> bool {
        self.fresh() && rejected != Some(self.access_token.as_str())
    }
    fn resolved(&self) -> ResolvedAuth {
        ResolvedAuth {
            access_token: self.access_token.clone(),
            project: self.project.clone(),
        }
    }
}

pub struct SubscriptionLogin {
    redirect_uri: String,
    state: String,
    verifier: String,
    exchanged: AtomicBool,
}

impl fmt::Debug for SubscriptionLogin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubscriptionLogin")
            .field("redirect_uri", &self.redirect_uri)
            .finish_non_exhaustive()
    }
}

impl SubscriptionLogin {
    pub fn new(redirect_uri: String) -> Result<Self, String> {
        if redirect_uri != SUBSCRIPTION_REDIRECT_URI {
            return Err(format!(
                "Antigravity OAuth requires redirect URI {SUBSCRIPTION_REDIRECT_URI}"
            ));
        }
        Ok(Self {
            redirect_uri,
            state: random_secret::<16>(RNG_ERR)?,
            verifier: random_secret::<32>(RNG_ERR)?,
            exchanged: AtomicBool::new(false),
        })
    }

    pub fn authorization_url(&self) -> Result<String, String> {
        pkce_auth_url(
            AUTHORIZE_URL,
            &self.verifier,
            &[
                ("access_type", "offline"),
                ("client_id", CLIENT_ID),
                ("code_challenge", ""),
                ("code_challenge_method", "S256"),
                ("prompt", "consent"),
                ("redirect_uri", &self.redirect_uri),
                ("response_type", "code"),
                ("scope", SCOPES),
                ("state", &self.state),
            ],
        )
    }

    pub fn state(&self) -> &str {
        &self.state
    }
    pub fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    fn callback_code(&self, callback: &str) -> Result<String, String> {
        let cb = callback.trim();
        let bad = "paste the Antigravity authorization code or full callback URL";
        if cb.is_empty() || cb.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(bad.into());
        }
        if !cb.contains([':', '?', '#', '&', '=']) {
            return Ok(cb.to_owned());
        }
        let msgs = [
            bad,
            "the Antigravity callback URL does not match this login",
            "the Antigravity callback contains duplicate OAuth parameters",
            "Antigravity OAuth state mismatch; start a new login",
            "the Antigravity callback has no authorization code",
        ];
        match parse_callback(cb, &self.redirect_uri, &self.state, true, msgs)? {
            Ok(code) => Ok(code),
            Err(_) => Err("Google declined or cancelled the Antigravity OAuth login".into()),
        }
    }

    pub async fn exchange(
        &self,
        response: &str,
        sender: Arc<dyn Sender>,
    ) -> Result<SubscriptionCredentials, String> {
        let code = self.callback_code(response)?;
        if self.exchanged.swap(true, Ordering::AcqRel) {
            return Err("this Antigravity login was already exchanged or has an uncertain outcome; start a new login".into());
        }
        let started = now();
        let pairs = [
            ("client_id", CLIENT_ID),
            ("client_secret", CLIENT_SECRET),
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("redirect_uri", self.redirect_uri.as_str()),
            ("code_verifier", self.verifier.as_str()),
        ];
        let token = wire_token(sender.as_ref(), &pairs)
            .await
            .map_err(WireError::msg)?;
        let refresh_token = token
            .refresh_token
            .clone()
            .filter(|t| !t.trim().is_empty())
            .ok_or("Google returned no refresh token; start a new login with consent")?;
        let expires_at = token.expiry(started).map_err(WireError::msg)?;
        let project = discover_project(sender.as_ref(), &token.access_token).await?;
        let creds = SubscriptionCredentials {
            access_token: token.access_token,
            refresh_token,
            expires_at,
            project,
        };
        creds.validate()?;
        Ok(creds)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ResolvedAuth {
    pub(crate) access_token: String,
    pub(crate) project: String,
}

#[derive(Clone)]
enum TokenState {
    Ready(SubscriptionCredentials),
    Rejected(SubscriptionCredentials),
    Refreshing(SubscriptionCredentials),
    Unsaved(SubscriptionCredentials, SubscriptionCredentials),
    Failed(SubscriptionCredentials, String),
}

impl TokenState {
    const fn creds(&self) -> &SubscriptionCredentials {
        match self {
            Self::Ready(c)
            | Self::Rejected(c)
            | Self::Refreshing(c)
            | Self::Unsaved(_, c)
            | Self::Failed(c, _) => c,
        }
    }
}

enum Action {
    Ready(ResolvedAuth),
    Refresh(SubscriptionCredentials, Option<String>),
    Retry,
}

struct RefreshFlight {
    done: Signal,
    outcome: Atom<Option<Result<ResolvedAuth, String>>>,
}

struct RefreshGuard<'a> {
    state: &'a Atom<TokenState>,
    flight: Option<(&'a SwapOption<RefreshFlight>, Arc<RefreshFlight>)>,
    fallback: Option<SubscriptionCredentials>,
}

impl Drop for RefreshGuard<'_> {
    fn drop(&mut self) {
        let Some(creds) = self.fallback.take() else {
            return;
        };
        if !mutated(Mutation::SubscriptionCancelDeadlocks) {
            self.state.update(|s| {
                if matches!(s, TokenState::Refreshing(_)) {
                    *s = TokenState::Rejected(creds.clone());
                }
            });
        }
        if let Some((slot, flight)) = self.flight.take() {
            clear_flight(slot, &flight);
            flight.done.fire();
        }
    }
}

pub(crate) enum SearchModelError {
    Fetch(String),
    Missing,
}

struct Inner {
    project: String,
    state: Atom<TokenState>,
    sender: Arc<dyn Sender>,
    flight: SingleFlight<Result<ResolvedAuth, String>>,
    refresh_flight: SwapOption<RefreshFlight>,
    search_model: Atom<Option<(String, String)>>,
    store: Atom<Option<SubscriptionStore>>,
}

#[derive(Clone)]
pub struct SubscriptionAuth {
    inner: Arc<Inner>,
}

impl PartialEq for SubscriptionAuth {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}
impl Eq for SubscriptionAuth {}
impl fmt::Debug for SubscriptionAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubscriptionAuth")
            .field("project", &self.inner.project)
            .finish_non_exhaustive()
    }
}

impl SubscriptionAuth {
    pub fn new(credentials: SubscriptionCredentials, sender: Arc<dyn Sender>) -> Self {
        let inner = Inner {
            project: credentials.project.clone(),
            state: Atom::new(TokenState::Ready(credentials)),
            sender,
            flight: SingleFlight::default(),
            refresh_flight: SwapOption::empty(),
            search_model: Atom::new(None),
            store: Atom::new(None),
        };
        Self {
            inner: Arc::new(inner),
        }
    }

    #[must_use]
    pub fn with_store(self, store: SubscriptionStore) -> Self {
        self.inner.store.set(Some(store));
        self
    }

    pub async fn discover(
        lookup: &(dyn Fn(&str) -> Option<String> + Sync),
        sender: Arc<dyn Sender>,
    ) -> Result<Self, String> {
        SubscriptionStore::locate(None, lookup)?
            .load_auth(sender)
            .await
    }

    pub fn project(&self) -> &str {
        &self.inner.project
    }

    pub(crate) fn current_project(&self) -> String {
        self.inner.state.read(|s| match s {
            TokenState::Refreshing(_) if mutated(Mutation::SubscriptionStaleProject) => {
                self.inner.project.clone()
            }
            other => other.creds().project.clone(),
        })
    }

    pub async fn available_models(&self) -> Result<Value, String> {
        let r = self.resolve_auth().await?;
        fetch_available_models(self.inner.sender.as_ref(), &r.access_token, &r.project).await
    }

    pub(crate) async fn web_search_model(&self) -> Result<String, SearchModelError> {
        let r = self.resolve_auth().await.map_err(SearchModelError::Fetch)?;
        let cached = self.inner.search_model.read(|c| {
            c.as_ref()
                .filter(|(p, _)| *p == r.project)
                .map(|(_, m)| m.clone())
        });
        if let Some(m) = cached {
            return Ok(m);
        }
        let catalog =
            fetch_available_models(self.inner.sender.as_ref(), &r.access_token, &r.project)
                .await
                .map_err(SearchModelError::Fetch)?;
        let model = catalog
            .get("webSearchModelIds")
            .and_then(|ids| ids.get(0))
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .map(str::to_owned)
            .ok_or(SearchModelError::Missing)?;
        self.inner
            .search_model
            .set(Some((r.project, model.clone())));
        Ok(model)
    }

    pub async fn token(&self) -> Result<String, String> {
        self.resolve_auth().await.map(|r| r.access_token)
    }

    pub(crate) async fn resolve_auth(&self) -> Result<ResolvedAuth, String> {
        self.inner.flight.run(|| self.resolve()).await
    }

    fn store(&self) -> Option<SubscriptionStore> {
        self.inner.store.read(Clone::clone)
    }

    fn set_ready(&self, creds: SubscriptionCredentials) -> ResolvedAuth {
        let r = creds.resolved();
        self.inner.state.set(TokenState::Ready(creds));
        r
    }

    async fn resolve(&self) -> Result<ResolvedAuth, String> {
        for _ in 0..2 {
            if let Some(running) = self.inner.refresh_flight.load_full() {
                running.done.wait().await;
                if let Some(outcome) = running.outcome.read(Clone::clone) {
                    return outcome;
                }
                continue;
            }
            match self.step().await? {
                Action::Ready(r) => {
                    assert!(!r.access_token.trim().is_empty());
                    return Ok(r);
                }
                Action::Refresh(c, rej) => return self.run_refresh(c, rej).await,
                Action::Retry => {}
            }
        }
        Err(CHANGING_ERR.into())
    }

    async fn step(&self) -> Result<Action, String> {
        match self.inner.state.read(Clone::clone) {
            TokenState::Ready(c) => {
                c.validate()?;
                if c.fresh() { self.check_ready_reload(c).await } else { self.prepare_refresh(c, None).await }
            }
            TokenState::Rejected(c) => {
                let rej = c.access_token.clone();
                self.prepare_refresh(c, Some(rej)).await
            }
            TokenState::Unsaved(prev, cur) => match self.persist(prev, cur, None).await? {
                Some(r) => Ok(Action::Ready(r)),
                None => Ok(Action::Retry),
            },
            TokenState::Refreshing(_) => {
                Err("Antigravity token refresh was interrupted and its outcome is unknown; sign in again".into())
            }
            TokenState::Failed(c, err) => {
                if !mutated(Mutation::SubscriptionLoginReloadSkipped)
                    && let Some(store) = self.store()
                    && let Ok(disk) = store.load().await
                    && disk != c
                {
                    if disk.fresh() && disk.access_token != c.access_token {
                        return Ok(Action::Ready(self.set_ready(disk)));
                    }
                    if disk.refresh_token != c.refresh_token {
                        self.inner.state.set(TokenState::Rejected(disk.clone()));
                        return Ok(Action::Refresh(disk, None));
                    }
                }
                Err(err)
            }
        }
    }

    async fn check_ready_reload(&self, creds: SubscriptionCredentials) -> Result<Action, String> {
        if !mutated(Mutation::SubscriptionLoginReloadSkipped)
            && let Some(store) = self.store()
            && let Ok(disk) = store.load().await
        {
            let adopt = disk.fresh()
                && disk != creds
                && (disk.refresh_token != creds.refresh_token
                    || disk.project != creds.project
                    || disk.expires_at >= creds.expires_at);
            if adopt {
                let ok = self.inner.state.update(|s| match s {
                    TokenState::Ready(_) => {
                        *s = TokenState::Ready(disk.clone());
                        true
                    }
                    TokenState::Rejected(r) if r.access_token != disk.access_token => {
                        *s = TokenState::Ready(disk.clone());
                        true
                    }
                    _ => false,
                });
                return Ok(if ok {
                    Action::Ready(disk.resolved())
                } else {
                    Action::Retry
                });
            }
            if !disk.fresh() && disk.refresh_token != creds.refresh_token {
                return Ok(Action::Refresh(disk, None));
            }
        }
        let race = !mutated(Mutation::SubscriptionReadyInvalidateRace)
            && !self.inner.state.read(
                |s| matches!(s, TokenState::Ready(c) if c.access_token == creds.access_token),
            );
        Ok(if race {
            Action::Retry
        } else {
            Action::Ready(creds.resolved())
        })
    }

    async fn prepare_refresh(
        &self,
        creds: SubscriptionCredentials,
        rej: Option<String>,
    ) -> Result<Action, String> {
        if !mutated(Mutation::SubscriptionCasDeadlocks)
            && let Some(store) = self.store()
            && let Ok(disk) = store.load().await
        {
            if disk.adoptable(rej.as_deref()) {
                return Ok(Action::Ready(self.set_ready(disk)));
            }
            if disk != creds {
                return Ok(Action::Refresh(disk, rej));
            }
        }
        Ok(Action::Refresh(creds, rej))
    }

    async fn run_refresh(
        &self,
        creds: SubscriptionCredentials,
        rej: Option<String>,
    ) -> Result<ResolvedAuth, String> {
        if mutated(Mutation::SubscriptionCancelDeadlocks)
            || mutated(Mutation::SubscriptionCancelDropsRotation)
        {
            return self.refresh_loop(creds, rej, true).await;
        }
        let flight = Arc::new(RefreshFlight {
            done: Signal::new(),
            outcome: Atom::new(None),
        });
        let existing = self
            .inner
            .refresh_flight
            .rcu(|cur| cur.clone().or_else(|| Some(Arc::clone(&flight))));
        if let Some(running) = existing {
            running.done.wait().await;
            return running
                .outcome
                .read(Clone::clone)
                .unwrap_or_else(|| Err(STOPPED_ERR.into()));
        }
        self.inner.state.set(TokenState::Refreshing(creds.clone()));
        let (auth, running) = (self.clone(), Arc::clone(&flight));
        nanocode_platform::spawn(async move {
            let mut guard = RefreshGuard {
                state: &auth.inner.state,
                flight: Some((&auth.inner.refresh_flight, Arc::clone(&running))),
                fallback: Some(creds.clone()),
            };
            let outcome = auth.detached_refresh(creds, rej).await;
            guard.fallback = None;
            if let Some((slot, fl)) = guard.flight.take() {
                fl.outcome.set(Some(outcome));
                clear_flight(slot, &fl);
                fl.done.fire();
            }
        });
        flight.done.wait().await;
        flight
            .outcome
            .read(Clone::clone)
            .unwrap_or_else(|| Err(STOPPED_ERR.into()))
    }

    async fn detached_refresh(
        &self,
        mut creds: SubscriptionCredentials,
        rej: Option<String>,
    ) -> Result<ResolvedAuth, String> {
        let mut _lock = None;
        if let Some(store) = self.store() {
            let lock = store.lock_refresh().await;
            if lock.is_some()
                && !mutated(Mutation::SubscriptionCasDeadlocks)
                && let Ok(disk) = store.load().await
            {
                if disk.adoptable(rej.as_deref()) {
                    return Ok(self.set_ready(disk));
                }
                if disk != creds {
                    creds = disk;
                    self.inner.state.set(TokenState::Refreshing(creds.clone()));
                }
            }
            _lock = lock;
        }
        self.refresh_loop(creds, rej, false).await
    }

    async fn refresh_loop(
        &self,
        mut creds: SubscriptionCredentials,
        rej: Option<String>,
        inline: bool,
    ) -> Result<ResolvedAuth, String> {
        for _ in 0..2 {
            self.inner.state.set(TokenState::Refreshing(creds.clone()));
            let mut guard = inline.then(|| RefreshGuard {
                state: &self.inner.state,
                flight: None,
                fallback: Some(creds.clone()),
            });
            let res = self.refresh_once(creds, rej.as_deref()).await;
            if let Some(g) = &mut guard {
                g.fallback = None;
            }
            match res? {
                Some(r) => {
                    assert!(!r.access_token.trim().is_empty());
                    return Ok(r);
                }
                None => creds = self.inner.state.read(|s| s.creds().clone()),
            }
        }
        Err(CHANGING_ERR.into())
    }

    async fn refresh_once(
        &self,
        creds: SubscriptionCredentials,
        rej: Option<&str>,
    ) -> Result<Option<ResolvedAuth>, String> {
        assert!(!creds.refresh_token.trim().is_empty());
        let started = now();
        let pairs = [
            ("client_id", CLIENT_ID),
            ("client_secret", CLIENT_SECRET),
            ("grant_type", "refresh_token"),
            ("refresh_token", creds.refresh_token.as_str()),
        ];
        let next = wire_token(self.inner.sender.as_ref(), &pairs)
            .await
            .and_then(|tok| {
                let expires_at = tok.expiry(started)?;
                let refresh_token = tok
                    .refresh_token
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or_else(|| creds.refresh_token.clone());
                let c = SubscriptionCredentials {
                    access_token: tok.access_token,
                    refresh_token,
                    expires_at,
                    project: creds.project.clone(),
                };
                c.validate().map_err(WireError::InvalidResponse)?;
                Ok(c)
            });
        match next {
            Ok(next) => {
                self.inner
                    .state
                    .set(TokenState::Unsaved(creds.clone(), next.clone()));
                self.persist(creds, next, rej).await
            }
            Err(WireError::InvalidGrant(err)) => self.handle_invalid_grant(creds, err, rej).await,
            Err(WireError::Transient(err) | WireError::InvalidResponse(err)) => {
                let state = if mutated(Mutation::SubscriptionTransientLatched) {
                    TokenState::Failed(creds, err.clone())
                } else {
                    TokenState::Rejected(creds)
                };
                self.inner.state.set(state);
                Err(err)
            }
        }
    }

    async fn handle_invalid_grant(
        &self,
        creds: SubscriptionCredentials,
        err: String,
        rej: Option<&str>,
    ) -> Result<Option<ResolvedAuth>, String> {
        if !mutated(Mutation::SubscriptionCasDeadlocks)
            && let Some(store) = self.store()
        {
            for (i, ms) in RECHECK_MS.into_iter().enumerate() {
                if i > 0 {
                    if mutated(Mutation::SubscriptionInvalidGrantPremature) {
                        break;
                    }
                    nanocode_platform::sleep(Duration::from_millis(ms)).await;
                }
                if let Ok(disk) = store.load().await
                    && disk != creds
                {
                    if disk.adoptable(rej) {
                        return Ok(Some(self.set_ready(disk)));
                    }
                    if disk.refresh_token != creds.refresh_token {
                        self.inner.state.set(TokenState::Rejected(disk));
                        return Ok(None);
                    }
                }
            }
        }
        self.inner.state.set(TokenState::Failed(creds, err.clone()));
        Err(err)
    }

    async fn persist(
        &self,
        prev: SubscriptionCredentials,
        creds: SubscriptionCredentials,
        rej: Option<&str>,
    ) -> Result<Option<ResolvedAuth>, String> {
        let Some(store) = self.store() else {
            return Ok(Some(self.set_ready(creds)));
        };
        let mut expected = prev.clone();
        for _ in 0..3 {
            if store.replace(&expected, &creds).await? {
                let usable = creds.expires_at > now();
                let r = self.set_ready(creds);
                return Ok(usable.then_some(r));
            }
            if mutated(Mutation::SubscriptionCasDeadlocks) {
                return Err("Antigravity credentials changed in another session; reload them or sign in again".into());
            }
            let disk = store.load().await?;
            let overwrite = !mutated(Mutation::SubscriptionCasDropsRotation)
                && creds.refresh_token != prev.refresh_token
                && disk.project == prev.project
                && (disk.refresh_token == prev.refresh_token || creds.expires_at > disk.expires_at);
            if overwrite {
                self.inner
                    .state
                    .set(TokenState::Unsaved(disk.clone(), creds.clone()));
                expected = disk;
                continue;
            }
            if disk.adoptable(rej.or(Some(prev.access_token.as_str()))) {
                return Ok(Some(self.set_ready(disk)));
            }
            self.inner.state.set(TokenState::Rejected(disk));
            return Ok(None);
        }
        Err(CHANGING_ERR.into())
    }

    pub fn invalidate(&self, rejected: &str) {
        self.inner.state.update(|s| {
            if let TokenState::Ready(c) = s
                && c.access_token == rejected
            {
                *s = TokenState::Rejected(c.clone());
            }
        });
    }
}

fn clear_flight(slot: &SwapOption<RefreshFlight>, flight: &Arc<RefreshFlight>) {
    slot.rcu(|cur| match cur {
        Some(c) if Arc::ptr_eq(c, flight) => None,
        other => other.clone(),
    });
}

pub trait SubscriptionStorage: Send + Sync {
    fn read<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Vec<u8>, String>>;
    fn write<'a>(&'a self, path: &'a Path, bytes: Vec<u8>) -> BoxFuture<'a, Result<(), String>>;
    fn compare_and_swap<'a>(
        &'a self,
        path: &'a Path,
        expected: SubscriptionCredentials,
        bytes: Vec<u8>,
    ) -> BoxFuture<'a, Result<bool, String>>;
}

#[derive(Clone)]
pub struct SubscriptionStore {
    path: PathBuf,
    storage: Arc<dyn SubscriptionStorage>,
    file_backed: bool,
}

impl fmt::Debug for SubscriptionStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubscriptionStore")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl SubscriptionStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            storage: Arc::new(FileStorage),
            file_backed: true,
        }
    }

    #[must_use]
    pub fn with_storage(mut self, storage: Arc<dyn SubscriptionStorage>) -> Self {
        self.storage = storage;
        self.file_backed = false;
        self
    }

    pub fn locate(
        configured: Option<PathBuf>,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, String> {
        locate_path(configured, lookup, STATE_FILE).map(Self::new)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn load(&self) -> Result<SubscriptionCredentials, String> {
        let bytes = self.storage.read(&self.path).await?;
        let c: SubscriptionCredentials = serde_json::from_slice(&bytes)
            .map_err(|_| "Antigravity subscription credentials file is invalid; sign in again")?;
        c.validate()?;
        Ok(c)
    }

    pub async fn save(&self, credentials: &SubscriptionCredentials) -> Result<(), String> {
        credentials.validate()?;
        let bytes = serde_json::to_vec(credentials)
            .map_err(|_| "could not encode Antigravity credentials")?;
        self.storage.write(&self.path, bytes).await
    }

    async fn replace(
        &self,
        expected: &SubscriptionCredentials,
        creds: &SubscriptionCredentials,
    ) -> Result<bool, String> {
        creds.validate()?;
        let bytes = serde_json::to_vec(creds)
            .map_err(|e| format!("could not encode Antigravity credentials: {e}"))?;
        self.storage
            .compare_and_swap(&self.path, expected.clone(), bytes)
            .await
    }

    async fn lock_refresh(&self) -> Option<RefreshLock> {
        if self.file_backed {
            acquire_refresh_lock(self.path.clone()).await
        } else {
            None
        }
    }

    pub async fn load_auth(&self, sender: Arc<dyn Sender>) -> Result<SubscriptionAuth, String> {
        Ok(SubscriptionAuth::new(self.load().await?, sender).with_store(self.clone()))
    }
}

struct FileStorage;
impl SubscriptionStorage for FileStorage {
    fn read<'a>(&'a self, p: &'a Path) -> BoxFuture<'a, Result<Vec<u8>, String>> {
        Box::pin(read_private(p.to_owned()))
    }
    fn write<'a>(&'a self, p: &'a Path, b: Vec<u8>) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            write_private::<SubscriptionCredentials>(p.to_owned(), b, None)
                .await
                .map(drop)
        })
    }
    fn compare_and_swap<'a>(
        &'a self,
        p: &'a Path,
        e: SubscriptionCredentials,
        b: Vec<u8>,
    ) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(write_private(p.to_owned(), b, Some(e)))
    }
}

enum WireError {
    InvalidGrant(String),
    Transient(String),
    InvalidResponse(String),
}

impl WireError {
    fn msg(self) -> String {
        match self {
            Self::InvalidGrant(m) | Self::Transient(m) | Self::InvalidResponse(m) => m,
        }
    }
}

#[derive(Deserialize)]
struct Token {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: u64,
    token_type: Option<String>,
}

impl Token {
    fn expiry(&self, started: u64) -> Result<u64, WireError> {
        if self.access_token.trim().is_empty()
            || self.expires_in == 0
            || self
                .token_type
                .as_deref()
                .is_some_and(|k| !k.eq_ignore_ascii_case("bearer"))
        {
            return Err(WireError::InvalidResponse(
                "Google returned an invalid Antigravity access token".into(),
            ));
        }
        started
            .checked_add(self.expires_in)
            .filter(|e| *e > now())
            .ok_or_else(|| {
                WireError::InvalidResponse(
                    "Google returned an invalid Antigravity token expiry".into(),
                )
            })
    }
}

fn redact(text: &str, secrets: &[&str]) -> String {
    let mut all = Vec::with_capacity(secrets.len() + 1);
    all.push(CLIENT_SECRET);
    all.extend_from_slice(secrets);
    redact_raw(text.trim(), &all)
}

async fn wire_call(
    sender: &dyn Sender,
    req: Request,
    secrets: &[&str],
) -> Result<Value, WireError> {
    let (resp, bytes) = send_timed(
        sender,
        req,
        TIMEOUT,
        |e| {
            format!(
                "Antigravity authentication request failed: {}",
                redact(e.detail(), secrets)
            )
        },
        |e| {
            format!(
                "Antigravity authentication response was interrupted: {}",
                redact(e.detail(), secrets)
            )
        },
        "Antigravity authentication request timed out",
    )
    .await
    .map_err(WireError::Transient)?;
    let status = resp.status.as_u16();
    if !(200..300).contains(&status) {
        let parsed = serde_json::from_slice::<Value>(&bytes).ok();
        let get = |ptr| {
            parsed
                .as_ref()
                .and_then(|v| jptr(v, ptr))
                .map(|t| redact(t, secrets))
                .filter(|t| !t.is_empty())
        };
        let desc = get("/error_description");
        if (400..500).contains(&status)
            && parsed.as_ref().and_then(|v| jstr(v, "error")) == Some("invalid_grant")
        {
            let msg = match desc {
                Some(d) => format!(
                    "Google revoked the Antigravity refresh token (invalid_grant: {d}); sign in again"
                ),
                None => {
                    "Google revoked the Antigravity refresh token (invalid_grant); sign in again"
                        .into()
                }
            };
            return Err(WireError::InvalidGrant(msg));
        }
        let detail = match (get("/error"), desc) {
            (Some(c), Some(d)) => Some(format!("{c}: {d}")),
            (Some(c), None) => Some(c),
            (None, _) => get("/error/message"),
        };
        let msg = match detail {
            Some(d) => format!("Antigravity authentication returned HTTP {status} ({d})"),
            None => format!("Antigravity authentication returned HTTP {status}"),
        };
        return Err(WireError::Transient(msg));
    }
    serde_json::from_slice(&bytes).map_err(|e| {
        WireError::InvalidResponse(format!(
            "Antigravity authentication returned invalid JSON: {e}"
        ))
    })
}

async fn wire_token(sender: &dyn Sender, pairs: &[(&str, &str)]) -> Result<Token, WireError> {
    let mut pairs = pairs.to_vec();
    pairs.sort_by_key(|(k, _)| *k);
    let secrets: Vec<&str> = pairs
        .iter()
        .filter(|(k, _)| {
            matches!(
                *k,
                "refresh_token" | "client_secret" | "code" | "code_verifier"
            )
        })
        .map(|(_, v)| *v)
        .collect();
    let mut headers = HeaderMap::new();
    headers.insert("user-agent", HeaderValue::from_static("Go-http-client/1.1"));
    let value = wire_call(sender, form_request(TOKEN_URL, &pairs, headers), &secrets).await?;
    serde_json::from_value(value).map_err(|e| {
        WireError::InvalidResponse(format!(
            "Google returned an invalid Antigravity token response: {e}"
        ))
    })
}

async fn api_request(
    sender: &dyn Sender,
    token: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> Result<Value, String> {
    let mut headers = HeaderMap::new();
    if body.is_some() {
        headers.insert("content-type", HeaderValue::from_static("application/json"));
    }
    headers.insert(
        "authorization",
        bearer_header(
            token,
            "Google returned a token that cannot be used as a bearer credential",
        )?,
    );
    headers.insert(
        "user-agent",
        HeaderValue::from_static(USER_AGENT_SUBSCRIPTION),
    );
    let req = Request {
        method,
        url: format!("{SUBSCRIPTION_BASE_URL}/{path}"),
        headers,
        body: body
            .map(|b| b.to_string().into_bytes())
            .unwrap_or_default()
            .into(),
    };
    wire_call(sender, req, &[token])
        .await
        .map_err(WireError::msg)
}

async fn onboard(sender: &dyn Sender, token: &str) -> Result<(), String> {
    let op = async {
        let mut resp = api_request(
            sender,
            token,
            Method::POST,
            "v1internal:onboardUser",
            Some(json!({"tierId":"free-tier","metadata":{"ideType":"ANTIGRAVITY"}})),
        )
        .await?;
        loop {
            if resp.get("error").is_some_and(|e| !e.is_null()) {
                return Err("Antigravity onboarding failed; finish account setup in Antigravity and sign in again".into());
            }
            if resp.get("done").and_then(Value::as_bool) == Some(true) {
                let ok = jptr(&resp, "/response/@type").is_some_and(|k| {
                    k.rsplit('/').next()
                        == Some("google.internal.cloud.code.v1internal.OnboardUserResponse")
                });
                return ok.then_some(()).ok_or_else(|| {
                    "Antigravity returned an invalid onboarding response; sign in again".into()
                });
            }
            let name = jstr(&resp, "name")
                .filter(|n| {
                    !n.is_empty()
                        && n.split('/').all(|p| {
                            !p.is_empty()
                                && p != "."
                                && p != ".."
                                && p.bytes().all(|b| {
                                    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')
                                })
                        })
                })
                .ok_or("Antigravity returned an invalid onboarding operation")?;
            let path = format!("v1internal/{name}");
            nanocode_platform::sleep(Duration::from_secs(1)).await;
            resp = api_request(sender, token, Method::GET, &path, None).await?;
        }
    };
    nanocode_platform::timeout(TIMEOUT, op).await.map_err(|_| {
        "Antigravity onboarding timed out; finish account setup in Antigravity and sign in again".to_owned()
    })?
}

async fn discover_project(sender: &dyn Sender, token: &str) -> Result<String, String> {
    let load = || {
        api_request(
            sender,
            token,
            Method::POST,
            "v1internal:loadCodeAssist",
            Some(json!({"metadata":{"ideType":"ANTIGRAVITY"}})),
        )
    };
    let mut loaded = load().await?;
    let has = |key, id_key| {
        loaded
            .get(key)
            .and_then(Value::as_array)
            .is_some_and(|ts| ts.iter().any(|t| jstr(t, id_key) == Some("free-tier")))
    };
    if !has("allowedTiers", "id") && has("ineligibleTiers", "tierId") {
        return Err("This Google account is not eligible for Antigravity; finish account validation in Antigravity and sign in again".into());
    }
    if loaded.get("currentTier").is_none_or(Value::is_null) {
        onboard(sender, token).await?;
        loaded = load().await?;
    }
    match loaded.get("cloudaicompanionProject") {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(p)) => Ok(p.clone()),
        _ => Err("Antigravity returned an invalid managed project".into()),
    }
}

async fn fetch_available_models(
    sender: &dyn Sender,
    token: &str,
    project: &str,
) -> Result<Value, String> {
    let body = if project.is_empty() {
        json!({})
    } else {
        json!({"project": project})
    };
    api_request(
        sender,
        token,
        Method::POST,
        "v1internal:fetchAvailableModels",
        Some(body),
    )
    .await
}
