use crate::http::{ClientError, PLAN_USER_AGENT};
use crate::oauth::{
    form_request, jstr, ju64, locate_path, now, parse_callback, pkce_auth_url, present,
    random_bytes, random_secret, read_private, send_timed, write_private,
};
use crate::wire::{Content, FunctionCall, InlineData, Part, Usage};
use nanocode_digest::Sha256;
use nanocode_http::header::{HeaderMap, HeaderName, HeaderValue};
use nanocode_http::layer::{BoxFuture, Sender};
use nanocode_sync::{Atom, SingleFlight};
use nanocode_sys::base64::{STANDARD, URL_SAFE_NO_PAD};
use nanocode_tempo::SigningKey;
use nanocode_url::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub const PLAN_CLIENT_ID_VAR: &str = "NANOCODE_GOOGLE_AI_PLAN_CLIENT_ID";
pub const PLAN_CLIENT_SECRET_VAR: &str = "NANOCODE_GOOGLE_AI_PLAN_CLIENT_SECRET";
pub const PLAN_CALLBACK_PATH: &str = "/oauth2callback";
pub const PLAN_LOGIN_COMMAND: &str = "nanocode login google-ai-plan";
pub const PLAN_STATE_FILE: &str = "google-ai-plan.json";
pub(crate) const PLAN_PATH: &str = "/v1beta/interactions:createPerUserQuota";
const AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const QUOTA_SCOPE: &str = "https://www.googleapis.com/auth/generative-language.peruserquota";
const SCOPES: &str =
    "openid email profile https://www.googleapis.com/auth/generative-language.peruserquota";
const ISSUERS: [&str; 2] = ["https://accounts.google.com", "accounts.google.com"];
const SKIP_SIGNATURE: &str = "skip_thought_signature_validator";
const RNG_ERR: &str = "could not generate secure Google AI plan OAuth randomness";

fn invalid(d: impl Into<String>) -> ClientError {
    ClientError::InvalidRequest(d.into())
}
fn decode(d: impl Into<String>) -> ClientError {
    ClientError::Decode(d.into())
}
fn sign_in_again(why: &str) -> String {
    format!(
        "the Google AI plan sign-in is no longer valid ({why}; invalid_grant): run `{PLAN_LOGIN_COMMAND}`"
    )
}
fn img_json(b: &InlineData) -> Value {
    json!({"type": "image", "mime_type": b.mime_type, "data": b.data})
}
fn txt_json(t: &str) -> Value {
    json!({"type": "text", "text": t})
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanClient {
    pub client_id: String,
    pub client_secret: String,
}

impl fmt::Debug for PlanClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PlanClient")
            .field("client_id", &self.client_id)
            .finish_non_exhaustive()
    }
}

impl PlanClient {
    pub fn from_env(lookup: &dyn Fn(&str) -> Option<String>) -> Result<Self, String> {
        let id = present(lookup(PLAN_CLIENT_ID_VAR));
        let secret = present(lookup(PLAN_CLIENT_SECRET_VAR));
        match (id, secret) {
            (Some(client_id), Some(client_secret)) => Ok(Self {
                client_id,
                client_secret,
            }),
            _ => Err(format!(
                "the Google AI plan sign-in needs a Google OAuth Desktop app client that Google approved for the plan: set {PLAN_CLIENT_ID_VAR} and {PLAN_CLIENT_SECRET_VAR}"
            )),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanCredentials {
    pub client: PlanClient,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: u64,
    pub dpop_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dpop_nonce: Option<String>,
}

impl fmt::Debug for PlanCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PlanCredentials")
            .field("client", &self.client)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

impl PlanCredentials {
    fn validate(&self) -> Result<(), String> {
        if self.client.client_id.trim().is_empty()
            || self.access_token.trim().is_empty()
            || self.refresh_token.trim().is_empty()
            || self.expires_at == 0
        {
            return Err(sign_in_again("its saved credentials are incomplete"));
        }
        load_dpop(&self.dpop_key).map(drop)
    }

    fn fresh(&self) -> bool {
        self.expires_at.saturating_sub(now()) > 300
    }
}

fn load_dpop(encoded: &str) -> Result<SigningKey, String> {
    let err = || sign_in_again("its saved DPoP key is invalid");
    let secret = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| err())?;
    SigningKey::p256(&secret).map_err(|_| err())
}

fn dpop_proof(
    key: &SigningKey,
    jti: &str,
    nonce: Option<&str>,
    iat: u64,
) -> Result<String, String> {
    let (x, y) = key.public_key();
    let header = json!({
        "alg": "ES256",
        "jwk": { "crv": "P-256", "kty": "EC", "x": URL_SAFE_NO_PAD.encode(x), "y": URL_SAFE_NO_PAD.encode(y) },
        "typ": "dpop+jwt",
    });
    let mut payload = json!({"htm": "POST", "htu": TOKEN_URL, "iat": iat, "jti": jti});
    if let Some(n) = nonce {
        payload["nonce"] = Value::String(n.to_owned());
    }
    let input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(payload.to_string())
    );
    let sig = key
        .sign_prehash(&Sha256::digest(input.as_bytes()))
        .map_err(|_| "could not sign the Google AI plan DPoP proof".to_owned())?;
    let mut raw = Vec::with_capacity(sig.r.len() + sig.s.len());
    raw.extend_from_slice(&sig.r);
    raw.extend_from_slice(&sig.s);
    Ok(format!("{input}.{}", URL_SAFE_NO_PAD.encode(raw)))
}

#[derive(Default, Deserialize)]
struct TokenBody {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    scope: Option<String>,
    id_token: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

impl TokenBody {
    fn describe(&self, status: u16) -> String {
        [
            Some(status.to_string()),
            self.error.clone(),
            self.error_description.clone(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ")
    }

    fn expiry(&self, started: u64) -> Result<u64, String> {
        self.expires_in
            .filter(|s| *s > 0)
            .and_then(|s| started.checked_add(s))
            .ok_or_else(|| "Google returned an invalid Google AI plan token expiry".to_owned())
    }
}

async fn post_token(
    sender: &dyn Sender,
    client: &PlanClient,
    pairs: &[(&str, &str)],
    proof: String,
) -> Result<(u16, TokenBody, Option<String>, Option<u64>), String> {
    let mut all = pairs.to_vec();
    all.extend([
        ("client_id", client.client_id.as_str()),
        ("client_secret", client.client_secret.as_str()),
    ]);
    let mut headers = HeaderMap::new();
    headers.insert("accept", HeaderValue::from_static("application/json"));
    headers.insert("user-agent", HeaderValue::from_static(PLAN_USER_AGENT));
    let mut proof = HeaderValue::from_str(&proof)
        .map_err(|_| "the Google AI plan DPoP proof is not a valid header")?;
    proof.set_sensitive(true);
    headers.insert(HeaderName::from_static("dpop"), proof);
    let req = form_request(TOKEN_URL, &all, headers);
    let (resp, bytes) = send_timed(
        sender,
        req,
        Duration::from_secs(30),
        |_| "the Google AI plan token request failed; its outcome is unknown, sign in again".into(),
        |_| "the Google AI plan token response was interrupted; sign in again".into(),
        "the Google AI plan token request timed out; its outcome is unknown, sign in again",
    )
    .await?;
    let hdr = |k: &str| {
        resp.headers
            .get(k)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let nonce = hdr("dpop-nonce");
    let server_time = hdr("date")
        .and_then(|d| nanocode_platform::parse_http_date(&d).ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    let body = serde_json::from_slice(&bytes).unwrap_or_else(|_| TokenBody {
        error_description: Some(String::from_utf8_lossy(&bytes).trim().to_owned()),
        ..TokenBody::default()
    });
    Ok((resp.status.as_u16(), body, nonce, server_time))
}

pub struct PlanLogin {
    client: PlanClient,
    redirect_uri: String,
    state: String,
    nonce: String,
    verifier: String,
    dpop: SigningKey,
    dpop_key: String,
    exchanged: AtomicBool,
}

impl fmt::Debug for PlanLogin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PlanLogin")
            .field("client", &self.client)
            .field("redirect_uri", &self.redirect_uri)
            .finish_non_exhaustive()
    }
}

impl PlanLogin {
    pub fn new(client: PlanClient, redirect_uri: String) -> Result<Self, String> {
        let url =
            Url::parse(&redirect_uri).map_err(|_| "the Google AI plan redirect URI is invalid")?;
        if url.scheme() != "http"
            || url.host_str() != Some("127.0.0.1")
            || url.port().is_none()
            || url.path() != PLAN_CALLBACK_PATH
        {
            return Err(format!(
                "the Google AI plan sign-in redirects to http://127.0.0.1:PORT{PLAN_CALLBACK_PATH}, not {redirect_uri}"
            ));
        }
        let (dpop, dpop_key) = loop {
            let secret = random_bytes::<32>(RNG_ERR)?;
            if let Ok(key) = SigningKey::p256(&secret) {
                break (key, URL_SAFE_NO_PAD.encode(secret));
            }
        };
        Ok(Self {
            client,
            redirect_uri,
            state: random_secret::<32>(RNG_ERR)?,
            nonce: random_secret::<32>(RNG_ERR)?,
            verifier: random_secret::<32>(RNG_ERR)?,
            dpop,
            dpop_key,
            exchanged: AtomicBool::new(false),
        })
    }

    pub fn authorization_url(&self) -> Result<String, String> {
        pkce_auth_url(
            AUTHORIZE_URL,
            &self.verifier,
            &[
                ("client_id", &self.client.client_id),
                ("code_challenge", ""),
                ("code_challenge_method", "S256"),
                ("nonce", &self.nonce),
                ("redirect_uri", &self.redirect_uri),
                ("response_type", "code"),
                ("scope", SCOPES),
                ("state", &self.state),
            ],
        )
    }

    pub fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    pub async fn exchange(
        &self,
        callback: &str,
        sender: Arc<dyn Sender>,
    ) -> Result<PlanCredentials, String> {
        let msgs = [
            "paste the full URL the browser ended on after signing in",
            "the Google AI plan callback URL does not match this sign-in",
            "the Google AI plan callback repeats an OAuth parameter",
            "Google AI plan sign-in state mismatch; start a new sign-in",
            "the Google AI plan callback has no authorization code",
        ];
        let code = match parse_callback(
            callback.trim(),
            &self.redirect_uri,
            &self.state,
            false,
            msgs,
        )? {
            Ok(code) => code,
            Err(e) if e == "access_denied" => {
                return Err("the Google AI plan sign-in was cancelled".into());
            }
            Err(e) => return Err(format!("the Google AI plan sign-in failed: {e}")),
        };
        if self.exchanged.swap(true, Ordering::AcqRel) {
            return Err("this Google AI plan sign-in was already exchanged or has an uncertain outcome; start a new sign-in".into());
        }
        let started = now();
        let jti = URL_SAFE_NO_PAD.encode(Sha256::digest(code.as_bytes()));
        let proof = dpop_proof(&self.dpop, &jti, None, started)?;
        let pairs = [
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("code_verifier", self.verifier.as_str()),
            ("redirect_uri", self.redirect_uri.as_str()),
        ];
        let (status, body, _, _) = post_token(sender.as_ref(), &self.client, &pairs, proof).await?;
        let (Some(access_token), Some(refresh_token), 200) = (
            body.access_token.clone().filter(|t| !t.is_empty()),
            body.refresh_token.clone().filter(|t| !t.is_empty()),
            status,
        ) else {
            return Err(format!(
                "the Google AI plan sign-in failed: {}",
                body.describe(status)
            ));
        };
        if !body
            .scope
            .as_deref()
            .unwrap_or_default()
            .split(' ')
            .any(|s| s == QUOTA_SCOPE)
        {
            return Err(
                "Google did not grant access to the Google AI plan; sign in again and allow it"
                    .into(),
            );
        }
        check_id_token(
            body.id_token.as_deref(),
            &self.nonce,
            &self.client.client_id,
        )?;
        let creds = PlanCredentials {
            client: self.client.clone(),
            access_token,
            refresh_token,
            expires_at: body.expiry(started)?,
            dpop_key: self.dpop_key.clone(),
            dpop_nonce: None,
        };
        creds.validate()?;
        Ok(creds)
    }
}

fn check_id_token(token: Option<&str>, nonce: &str, client_id: &str) -> Result<(), String> {
    let bad = || "Google returned an ID token that failed validation".to_owned();
    let payload = token
        .and_then(|t| t.split('.').nth(1))
        .ok_or("Google returned no ID token")?;
    let bytes = URL_SAFE_NO_PAD.decode(payload).map_err(|_| bad())?;
    let claims: Value = serde_json::from_slice(&bytes).map_err(|_| bad())?;
    let ok = jstr(&claims, "iss").is_some_and(|i| ISSUERS.contains(&i))
        && jstr(&claims, "aud") == Some(client_id)
        && jstr(&claims, "nonce") == Some(nonce)
        && ju64(&claims, "exp").unwrap_or(0) > now();
    ok.then_some(()).ok_or_else(bad)
}

#[derive(Clone)]
enum TokenState {
    Ready(PlanCredentials),
    Rejected(PlanCredentials),
    Refreshing,
    Unsaved(PlanCredentials, PlanCredentials),
    Failed(String),
}

struct Inner {
    state: Atom<TokenState>,
    sender: Arc<dyn Sender>,
    flight: SingleFlight<Result<String, String>>,
    store: Atom<Option<PlanStore>>,
}

#[derive(Clone)]
pub struct PlanAuth {
    inner: Arc<Inner>,
}

impl PartialEq for PlanAuth {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}
impl Eq for PlanAuth {}
impl fmt::Debug for PlanAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PlanAuth").finish_non_exhaustive()
    }
}

impl PlanAuth {
    pub fn new(credentials: PlanCredentials, sender: Arc<dyn Sender>) -> Self {
        let inner = Inner {
            state: Atom::new(TokenState::Ready(credentials)),
            sender,
            flight: SingleFlight::default(),
            store: Atom::new(None),
        };
        Self {
            inner: Arc::new(inner),
        }
    }

    #[must_use]
    pub fn with_store(self, store: PlanStore) -> Self {
        self.inner.store.set(Some(store));
        self
    }

    pub async fn discover(
        lookup: &(dyn Fn(&str) -> Option<String> + Sync),
        sender: Arc<dyn Sender>,
    ) -> Result<Self, String> {
        PlanStore::locate(None, lookup)?.load_auth(sender).await
    }

    pub async fn token(&self) -> Result<String, String> {
        self.inner.flight.run(|| self.resolve()).await
    }

    async fn resolve(&self) -> Result<String, String> {
        let creds = match self.inner.state.read(Clone::clone) {
            TokenState::Ready(c) => {
                c.validate()?;
                if c.fresh() {
                    return Ok(c.access_token);
                }
                c
            }
            TokenState::Rejected(c) => c,
            TokenState::Unsaved(prev, cur) => return self.persist(prev, cur).await,
            TokenState::Refreshing => {
                return Err(sign_in_again(
                    "a token refresh was interrupted and its outcome is unknown",
                ));
            }
            TokenState::Failed(err) => return Err(err),
        };
        self.inner.state.set(TokenState::Refreshing);
        match self.refresh(&creds).await {
            Ok(next) => {
                self.inner
                    .state
                    .set(TokenState::Unsaved(creds.clone(), next.clone()));
                self.persist(creds, next).await
            }
            Err(err) => {
                let state = if err.contains("invalid_grant") || err.contains("sign in again") {
                    TokenState::Failed(err.clone())
                } else {
                    TokenState::Rejected(creds)
                };
                self.inner.state.set(state);
                Err(err)
            }
        }
    }

    async fn refresh(&self, creds: &PlanCredentials) -> Result<PlanCredentials, String> {
        let dpop = load_dpop(&creds.dpop_key)?;
        let (mut nonce, mut iat) = (creds.dpop_nonce.clone(), None);
        for attempt in 0..=2 {
            let started = now();
            let jti = random_secret::<24>(RNG_ERR)?;
            let proof = dpop_proof(&dpop, &jti, nonce.as_deref(), iat.unwrap_or(started))?;
            let pairs = [
                ("grant_type", "refresh_token"),
                ("refresh_token", creds.refresh_token.as_str()),
            ];
            let (status, body, reply_nonce, server_time) =
                post_token(self.inner.sender.as_ref(), &creds.client, &pairs, proof).await?;
            if attempt < 2 {
                match (body.error.as_deref(), &reply_nonce, server_time) {
                    (Some("use_dpop_nonce"), Some(fresh), _) if nonce.as_ref() != Some(fresh) => {
                        nonce = Some(fresh.clone());
                        continue;
                    }
                    (Some("invalid_dpop_proof"), _, Some(srv)) if iat.is_none() => {
                        iat = Some(srv);
                        continue;
                    }
                    _ => {}
                }
            }
            let Some(access_token) = body
                .access_token
                .clone()
                .filter(|t| status == 200 && !t.is_empty())
            else {
                return Err(match body.error.as_deref() {
                    Some(e @ ("invalid_grant" | "unauthorized_client")) => {
                        sign_in_again(&format!("Google ended it with {e}"))
                    }
                    _ => format!(
                        "the Google AI plan token refresh failed: {}",
                        body.describe(status)
                    ),
                });
            };
            let refresh_token = body
                .refresh_token
                .clone()
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| creds.refresh_token.clone());
            let next = PlanCredentials {
                client: creds.client.clone(),
                access_token,
                refresh_token,
                expires_at: body.expiry(started)?,
                dpop_key: creds.dpop_key.clone(),
                dpop_nonce: reply_nonce.or(nonce),
            };
            next.validate()?;
            return Ok(next);
        }
        unreachable!()
    }

    async fn persist(
        &self,
        prev: PlanCredentials,
        creds: PlanCredentials,
    ) -> Result<String, String> {
        if let Some(store) = self.inner.store.read(Clone::clone) {
            store.replace(&prev, &creds).await?;
        }
        self.inner.state.set(TokenState::Ready(creds.clone()));
        Ok(creds.access_token)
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

pub trait PlanStorage: Send + Sync {
    fn read<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Vec<u8>, String>>;
    fn write<'a>(&'a self, path: &'a Path, bytes: Vec<u8>) -> BoxFuture<'a, Result<(), String>>;
    fn compare_and_swap<'a>(
        &'a self,
        path: &'a Path,
        expected: PlanCredentials,
        bytes: Vec<u8>,
    ) -> BoxFuture<'a, Result<bool, String>>;
}

#[derive(Clone)]
pub struct PlanStore {
    path: PathBuf,
    storage: Arc<dyn PlanStorage>,
}

impl fmt::Debug for PlanStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PlanStore")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl PlanStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            storage: Arc::new(FileStorage),
        }
    }

    #[must_use]
    pub fn with_storage(mut self, storage: Arc<dyn PlanStorage>) -> Self {
        self.storage = storage;
        self
    }

    pub fn locate(
        configured: Option<PathBuf>,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, String> {
        locate_path(configured, lookup, PLAN_STATE_FILE).map(Self::new)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn load(&self) -> Result<PlanCredentials, String> {
        let bytes = self.storage.read(&self.path).await?;
        let c: PlanCredentials = serde_json::from_slice(&bytes)
            .map_err(|_| "the Google AI plan credentials file is invalid; sign in again")?;
        c.validate()?;
        Ok(c)
    }

    fn encode(creds: &PlanCredentials) -> Result<Vec<u8>, String> {
        creds.validate()?;
        serde_json::to_vec(creds)
            .map_err(|_| "could not encode the Google AI plan credentials".into())
    }

    pub async fn save(&self, credentials: &PlanCredentials) -> Result<(), String> {
        self.storage
            .write(&self.path, Self::encode(credentials)?)
            .await
    }

    async fn replace(
        &self,
        expected: &PlanCredentials,
        creds: &PlanCredentials,
    ) -> Result<(), String> {
        if self
            .storage
            .compare_and_swap(&self.path, expected.clone(), Self::encode(creds)?)
            .await?
        {
            Ok(())
        } else {
            Err("the Google AI plan credentials changed in another session; reload them or sign in again".into())
        }
    }

    pub async fn load_auth(&self, sender: Arc<dyn Sender>) -> Result<PlanAuth, String> {
        Ok(PlanAuth::new(self.load().await?, sender).with_store(self.clone()))
    }
}

struct FileStorage;
impl PlanStorage for FileStorage {
    fn read<'a>(&'a self, p: &'a Path) -> BoxFuture<'a, Result<Vec<u8>, String>> {
        Box::pin(read_private(p.to_owned()))
    }
    fn write<'a>(&'a self, p: &'a Path, b: Vec<u8>) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            write_private::<PlanCredentials>(p.to_owned(), b, None)
                .await
                .map(drop)
        })
    }
    fn compare_and_swap<'a>(
        &'a self,
        p: &'a Path,
        e: PlanCredentials,
        b: Vec<u8>,
    ) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(write_private(p.to_owned(), b, Some(e)))
    }
}

fn expect_obj(v: Value, err: &str) -> Result<Map<String, Value>, ClientError> {
    match v {
        Value::Object(m) => Ok(m),
        _ => Err(invalid(err)),
    }
}

fn expect_arr(v: Value, err: &str) -> Result<Vec<Value>, ClientError> {
    match v {
        Value::Array(a) => Ok(a),
        _ => Err(invalid(err)),
    }
}

pub(crate) fn request(model: &str, body: &str) -> Result<String, ClientError> {
    let req: Map<String, Value> = serde_json::from_str(body).map_err(|e| invalid(e.to_string()))?;
    let mut out = Map::from_iter([
        ("model".into(), Value::String(model.to_owned())),
        ("store".into(), Value::Bool(false)),
        ("stream".into(), Value::Bool(true)),
    ]);
    for (k, v) in req {
        match k.as_str() {
            "contents" => {
                out.insert("input".into(), Value::Array(steps(v)?));
            }
            "systemInstruction" => {
                let c: Content = serde_json::from_value(v).map_err(|e| invalid(e.to_string()))?;
                let mut texts = Vec::with_capacity(c.parts.len());
                for p in c.parts.iter() {
                    match (&p.text, &p.function_call, &p.function_response) {
                        (Some(t), None, None) => texts.push(t.as_str()),
                        _ => {
                            return Err(invalid(
                                "the system instruction holds a part that is not text",
                            ));
                        }
                    }
                }
                out.insert("system_instruction".into(), Value::String(texts.join("\n")));
            }
            "tools" => {
                let ts = convert_tools(v)?;
                if !ts.is_empty() {
                    out.insert("tools".into(), Value::Array(ts));
                }
            }
            "generationConfig" => {
                let cfg = convert_generation(v)?;
                if !cfg.is_empty() {
                    out.insert("generation_config".into(), Value::Object(cfg));
                }
            }
            "labels" => {}
            other => {
                return Err(invalid(format!(
                    "the Google AI plan route does not support the {other} request field"
                )));
            }
        }
    }
    Ok(Value::Object(out).to_string())
}

fn convert_tools(value: Value) -> Result<Vec<Value>, ClientError> {
    let mut out = Vec::new();
    for entry in expect_arr(value, "tools is not an array")? {
        for (kind, v) in expect_obj(entry, "a tools entry is not an object")? {
            if kind != "functionDeclarations" {
                return Err(invalid(format!(
                    "the Google AI plan route does not support the {kind} tool"
                )));
            }
            for decl in expect_arr(v, "functionDeclarations is not an array")? {
                let mut f = Map::from_iter([("type".into(), Value::String("function".into()))]);
                for (k, v) in expect_obj(decl, "a function declaration is not an object")? {
                    match k.as_str() {
                        "name" | "description" => {
                            f.insert(k, v);
                        }
                        "parametersJsonSchema" => {
                            f.insert("parameters".into(), v);
                        }
                        "parameters" => {
                            f.insert("parameters".into(), json_schema(v));
                        }
                        other => {
                            return Err(invalid(format!(
                                "the Google AI plan route does not support the function declaration field {other}"
                            )));
                        }
                    }
                }
                out.push(Value::Object(f));
            }
        }
    }
    Ok(out)
}

fn json_schema(value: Value) -> Value {
    match value {
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(k, v)| match (k.as_str(), v) {
                    ("type", Value::String(s)) => (k, Value::String(s.to_ascii_lowercase())),
                    (
                        "minItems" | "maxItems" | "minLength" | "maxLength" | "minProperties"
                        | "maxProperties",
                        Value::String(s),
                    ) => {
                        let v = s
                            .parse::<u64>()
                            .map_or(Value::String(s), |n| Value::Number(n.into()));
                        (k, v)
                    }
                    (_, v) => (k, json_schema(v)),
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(json_schema).collect()),
        v => v,
    }
}

fn convert_generation(value: Value) -> Result<Map<String, Value>, ClientError> {
    let mut out = Map::new();
    for (k, v) in expect_obj(value, "generationConfig is not an object")? {
        match k.as_str() {
            "maxOutputTokens" => {
                out.insert("max_output_tokens".into(), v);
            }
            "candidateCount" if v == json!(1) => {}
            "thinkingConfig" => {
                for (tk, tv) in expect_obj(v, "thinkingConfig is not an object")? {
                    match (tk.as_str(), tv) {
                        ("thinkingLevel", Value::String(l)) => {
                            out.insert(
                                "thinking_level".into(),
                                Value::String(l.to_ascii_lowercase()),
                            );
                        }
                        ("includeThoughts", Value::Bool(b)) => {
                            let s = if b { "auto" } else { "none" };
                            out.insert("thinking_summaries".into(), Value::String(s.into()));
                        }
                        (other, _) => {
                            return Err(invalid(format!(
                                "the Google AI plan route does not support thinkingConfig.{other}; its models take a thinkingLevel"
                            )));
                        }
                    }
                }
            }
            other => {
                return Err(invalid(format!(
                    "the Google AI plan route does not support generationConfig.{other}"
                )));
            }
        }
    }
    Ok(out)
}

fn decode_sig(sig: &str) -> String {
    match STANDARD.decode(sig) {
        Ok(b) if b == SKIP_SIGNATURE.as_bytes() => SKIP_SIGNATURE.to_owned(),
        _ => sig.to_owned(),
    }
}

fn steps(value: Value) -> Result<Vec<Value>, ClientError> {
    let contents: Vec<Content> =
        serde_json::from_value(value).map_err(|e| invalid(e.to_string()))?;
    let (mut steps, mut pending) = (Vec::new(), VecDeque::new());
    for (i, c) in contents.iter().enumerate() {
        match c.role.as_str() {
            "user" => user_steps(&c.parts, &mut pending, &mut steps)?,
            "model" => model_steps(i, &c.parts, &mut pending, &mut steps)?,
            role => return Err(invalid(format!("contents has an unknown role {role:?}"))),
        }
    }
    Ok(steps)
}

fn user_steps(
    parts: &[Part],
    pending: &mut VecDeque<(String, String)>,
    steps: &mut Vec<Value>,
) -> Result<(), ClientError> {
    let mut inputs = Vec::new();
    let flush = |inputs: &mut Vec<Value>, steps: &mut Vec<Value>| {
        if !inputs.is_empty() {
            steps.push(json!({"type": "user_input", "content": std::mem::take(inputs)}));
        }
    };
    for p in parts {
        if let Some(r) = &p.function_response {
            flush(&mut inputs, steps);
            let pos = pending.iter().position(|(id, name)| match &r.id {
                Some(w) => id == w,
                None => *name == r.name,
            });
            let (call_id, _) = pos.and_then(|i| pending.remove(i)).ok_or_else(|| {
                invalid(format!(
                    "the function response for {} answers no call",
                    r.name
                ))
            })?;
            let mut result = r.response.clone();
            let media: Vec<Value> = r
                .parts
                .iter()
                .filter_map(|p| p.inline_data.as_ref().map(img_json))
                .collect();
            if !media.is_empty()
                && let Some(obj) = result.as_object_mut()
            {
                obj.insert("parts".into(), Value::Array(media));
            }
            steps.push(json!({"type": "function_result", "call_id": call_id, "name": r.name, "result": result}));
        } else if let Some(t) = &p.text {
            inputs.push(txt_json(t));
        } else if let Some(b) = &p.inline_data {
            inputs.push(img_json(b));
        } else {
            return Err(invalid(
                "a user part is neither text, inline data nor a function response",
            ));
        }
    }
    flush(&mut inputs, steps);
    Ok(())
}

fn push_output(steps: &mut Vec<Value>, start: usize, item: Value) {
    if steps.len() > start
        && let Some(last) = steps.last_mut()
        && last["type"] == "model_output"
        && let Some(Value::Array(c)) = last.get_mut("content")
    {
        c.push(item);
    } else {
        steps.push(json!({"type": "model_output", "content": [item]}));
    }
}

fn model_steps(
    idx: usize,
    parts: &[Part],
    pending: &mut VecDeque<(String, String)>,
    steps: &mut Vec<Value>,
) -> Result<(), ClientError> {
    let (start, mut signed) = (steps.len(), false);
    for (pos, p) in parts.iter().enumerate() {
        if p.is_thought() {
            let mut step = json!({"type": "thought"});
            if let Some(s) = p.text.as_deref().filter(|s| !s.is_empty()) {
                step["summary"] = json!([txt_json(s)]);
            }
            if let Some(v) = &p.thought_signature {
                step["signature"] = Value::String(decode_sig(v));
                signed = true;
            }
            steps.push(step);
            continue;
        }
        if let Some(v) = &p.thought_signature {
            let val = Value::String(decode_sig(v));
            if steps.len() > start
                && let Some(last) = steps.last_mut()
                && last["type"] == "thought"
                && last.get("signature").is_none()
            {
                last["signature"] = val;
            } else {
                steps.push(json!({"type": "thought", "signature": val}));
            }
            signed = true;
        }
        if let Some(c) = &p.function_call {
            if !signed {
                steps.push(json!({"type": "thought", "signature": SKIP_SIGNATURE}));
                signed = true;
            }
            let id = c.id.clone().unwrap_or_else(|| format!("call_{idx}_{pos}"));
            pending.push_back((id.clone(), c.name.clone()));
            let args = if c.args.is_null() {
                json!({})
            } else {
                c.args.clone()
            };
            steps.push(
                json!({"type": "function_call", "id": id, "name": c.name, "arguments": args}),
            );
        } else if let Some(t) = &p.text {
            if !t.is_empty() {
                push_output(steps, start, txt_json(t));
            }
        } else if let Some(b) = &p.inline_data {
            push_output(steps, start, img_json(b));
        } else {
            return Err(invalid(
                "a model part is neither text, inline data, a thought nor a function call",
            ));
        }
    }
    Ok(())
}

enum Open {
    Thought(String),
    Output,
    Call {
        id: String,
        name: String,
        arguments: Value,
        streamed: String,
    },
}

#[derive(Default)]
pub(crate) struct Stream {
    open: HashMap<u64, Open>,
    status: Option<String>,
    usage: Usage,
}

fn thought_part(t: &str) -> Part {
    Part {
        text: Some(t.to_owned()),
        thought: Some(true),
        ..Part::default()
    }
}

fn summary_texts(items: Option<&Value>) -> Vec<Part> {
    items
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|i| jstr(i, "type") == Some("text"))
        .filter_map(|i| jstr(i, "text").filter(|t| !t.is_empty()))
        .map(thought_part)
        .collect()
}

impl Stream {
    pub(crate) fn event(&mut self, data: &str) -> Result<Vec<Part>, ClientError> {
        let ev: Value = serde_json::from_str(data).map_err(|e| decode(format!("{e}: {data}")))?;
        let idx = || {
            ju64(&ev, "index")
                .ok_or_else(|| decode(format!("an Interactions step event has no index: {data}")))
        };
        match jstr(&ev, "event_type") {
            Some("step.start") => self.start(idx()?, ev.get("step").unwrap_or(&Value::Null)),
            Some("step.delta") => self.delta(idx()?, ev.get("delta").unwrap_or(&Value::Null)),
            Some("step.stop") => self.stop(idx()?),
            Some("interaction.completed") => {
                self.completed(ev.get("interaction").unwrap_or(&Value::Null))?;
                Ok(Vec::new())
            }
            Some("error") => {
                let err = ev.get("error").map_or_else(String::new, Value::to_string);
                Err(decode(format!(
                    "the Interactions stream reported an error: {err}"
                )))
            }
            Some(_) => Ok(Vec::new()),
            None => Err(decode(format!(
                "an Interactions event has no event_type: {data}"
            ))),
        }
    }

    fn start(&mut self, index: u64, step: &Value) -> Result<Vec<Part>, ClientError> {
        let (open, parts) = match jstr(step, "type") {
            Some("thought") => (
                Open::Thought(jstr(step, "signature").unwrap_or_default().into()),
                summary_texts(step.get("summary")),
            ),
            Some("model_output") => (
                Open::Output,
                step.get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|i| jstr(i, "text").filter(|t| !t.is_empty()))
                    .map(Part::text)
                    .collect(),
            ),
            Some("function_call") => (
                Open::Call {
                    id: jstr(step, "id")
                        .ok_or_else(|| decode("an Interactions function call has no id"))?
                        .into(),
                    name: jstr(step, "name")
                        .ok_or_else(|| decode("an Interactions function call has no name"))?
                        .into(),
                    arguments: step.get("arguments").cloned().unwrap_or_else(|| json!({})),
                    streamed: String::new(),
                },
                Vec::new(),
            ),
            other => {
                return Err(decode(format!(
                    "the Interactions stream started a step nanocode did not request: {other:?}"
                )));
            }
        };
        self.open.insert(index, open);
        Ok(parts)
    }

    fn delta(&mut self, index: u64, delta: &Value) -> Result<Vec<Part>, ClientError> {
        let open = self.open.get_mut(&index).ok_or_else(|| {
            decode(format!(
                "an Interactions delta names step {index}, which is not open"
            ))
        })?;
        match (jstr(delta, "type"), open) {
            (Some("text"), Open::Output) => {
                Ok(jstr(delta, "text").map(Part::text).into_iter().collect())
            }
            (Some("text"), Open::Thought(_)) => {
                Ok(jstr(delta, "text").map(thought_part).into_iter().collect())
            }
            (Some("thought_summary"), Open::Thought(_)) => Ok(summary_texts(
                delta.get("content").map(|c| json!([c])).as_ref(),
            )),
            (Some("thought_signature"), Open::Thought(sig)) => {
                sig.push_str(jstr(delta, "signature").unwrap_or_default());
                Ok(Vec::new())
            }
            (Some("arguments_delta"), Open::Call { streamed, .. }) => {
                streamed.push_str(jstr(delta, "arguments").unwrap_or_default());
                Ok(Vec::new())
            }
            (kind, _) => Err(decode(format!(
                "the Interactions stream sent a {kind:?} delta for step {index}, which cannot take it"
            ))),
        }
    }

    fn stop(&mut self, index: u64) -> Result<Vec<Part>, ClientError> {
        let open = self.open.remove(&index).ok_or_else(|| {
            decode(format!(
                "an Interactions stop names step {index}, which is not open"
            ))
        })?;
        Ok(match open {
            Open::Thought(sig) if !sig.is_empty() => vec![Part {
                text: Some(String::new()),
                thought: Some(true),
                thought_signature: Some(sig),
                ..Part::default()
            }],
            Open::Thought(_) | Open::Output => Vec::new(),
            Open::Call {
                id,
                name,
                arguments,
                streamed,
            } => {
                let args = if streamed.is_empty() {
                    arguments
                } else {
                    serde_json::from_str(&streamed).map_err(|e| {
                        decode(format!(
                            "the arguments of the {name} call are not JSON: {e}"
                        ))
                    })?
                };
                let call = FunctionCall {
                    id: Some(id),
                    name,
                    args,
                };
                vec![Part {
                    function_call: Some(call),
                    ..Part::default()
                }]
            }
        })
    }

    fn completed(&mut self, interaction: &Value) -> Result<(), ClientError> {
        let status = jstr(interaction, "status")
            .ok_or_else(|| decode("interaction.completed has no status"))?;
        if status == "failed" {
            let errs = interaction
                .get("errors")
                .map_or_else(String::new, Value::to_string);
            return Err(decode(format!("the interaction failed: {errs}")));
        }
        let u = interaction.get("usage").unwrap_or(&Value::Null);
        let c = |k| ju64(u, k).unwrap_or(0);
        self.usage = Usage {
            prompt_token_count: c("total_input_tokens"),
            candidates_token_count: c("total_output_tokens"),
            cached_content_token_count: c("total_cached_tokens"),
            thoughts_token_count: c("total_thought_tokens"),
            total_token_count: c("total_tokens"),
        };
        self.status = Some(status.to_owned());
        Ok(())
    }

    pub(crate) fn finish(&self) -> Result<Option<(String, Usage)>, ClientError> {
        let Some(status) = &self.status else {
            return Ok(None);
        };
        let reason = match status.as_str() {
            "completed" | "requires_action" => "STOP",
            "incomplete" => "MAX_TOKENS",
            other => return Err(decode(format!("the interaction ended with status {other}"))),
        };
        Ok(Some((reason.to_owned(), self.usage)))
    }
}
