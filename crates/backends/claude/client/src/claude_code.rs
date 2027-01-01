use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};

use nanocode_executor::process::Command;
use nanocode_home::claim::{Claim, Claimed};
use nanocode_http::header::HeaderValue;
use nanocode_trace::Instrument as _;
use serde_json::{Value, json};

use crate::{
    ClaudeAccessToken, ClaudeAuthFuture, ClaudeAuthUnavailable, ClaudeClient, ClaudeTokenSource,
    RefreshingClaudeAuth,
};

const KEYCHAIN_SERVICE: &str = "Claude Code-credentials";
const SECURE_STORAGE_DIR_ENV: &str = "CLAUDE_SECURESTORAGE_CONFIG_DIR";
const TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const REFRESH_MARGIN: Duration = Duration::from_secs(5 * 60);
const REFRESH_TIMEOUT: Duration = Duration::from_secs(30);
const KEYCHAIN_COMMAND_LIMIT: usize = 4032;
const CLAIM_FILE: &str = ".nanocode-oauth-refresh";
const CLAIM_LIFETIME: Duration = REFRESH_TIMEOUT.saturating_mul(2);
const CLAIM_POLL: Duration = Duration::from_millis(100);

#[derive(Clone)]
struct ClaudeCodeLogin {
    http: nanocode_http::Client,
    directory: Option<PathBuf>,
}

fn nfc(path: &std::ffi::OsStr) -> String {
    use unicode_normalization::UnicodeNormalization as _;
    path.to_string_lossy().nfc().collect()
}
fn hex_bytes(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn unavail(reason: impl Into<String>) -> ClaudeAuthUnavailable {
    let reason = reason.into();
    nanocode_trace::warn!(target: "nanocode_claude", reason = reason.as_str(), "Claude Code login unavailable");
    ClaudeAuthUnavailable::new(reason)
}

fn keychain_service() -> String {
    let scoped = match std::env::var_os(SECURE_STORAGE_DIR_ENV) {
        Some(d) => Some(d).filter(|d| !d.is_empty()),
        None => std::env::var_os(nanocode_home::CLAUDE_CONFIG_DIR_ENV).filter(|d| !d.is_empty()),
    };
    match scoped {
        Some(d) => format!(
            "{KEYCHAIN_SERVICE}-{}",
            &crate::subscription_wire::hex_digest(nfc(&d).as_bytes())[..8]
        ),
        None => KEYCHAIN_SERVICE.to_owned(),
    }
}

fn keychain_account() -> Option<String> {
    let user = std::env::var("USER").ok().filter(|u| !u.is_empty())?;
    Some(
        if user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            user
        } else {
            "claude-code-user".to_owned()
        },
    )
}

fn credentials_directory(home: &nanocode_home::AgentHome) -> PathBuf {
    match std::env::var_os(SECURE_STORAGE_DIR_ENV) {
        Some(d) if !d.is_empty() => PathBuf::from(nfc(&d)),
        Some(_) => home
            .user_home()
            .map_or_else(|| home.claude_home().to_path_buf(), |u| u.join(".claude")),
        None => home.claude_home().to_path_buf(),
    }
}

enum Store {
    Keychain {
        service: String,
        account: Option<String>,
    },
    File(PathBuf),
}

struct Login {
    store: Store,
    document: Value,
    directory: PathBuf,
}

impl Login {
    async fn load(explicit: Option<&Path>) -> Result<Self, ClaudeAuthUnavailable> {
        let directory = match explicit {
            Some(d) => d.to_path_buf(),
            None => credentials_directory(
                &nanocode_home::AgentHome::from_env().map_err(|e| unavail(e.to_string()))?,
            ),
        };
        let path = directory.join(".credentials.json");
        let mut keychain = None;
        if cfg!(target_os = "macos") && explicit.is_none() {
            let (service, account) = (keychain_service(), keychain_account());
            let mut cmd = Command::new("security");
            cmd.arg("find-generic-password");
            if let Some(acc) = &account {
                cmd.args(["-a", acc]);
            }
            let out = cmd
                .args(["-w", "-s", &service])
                .output()
                .await
                .map_err(|e| unavail(format!("keychain lookup failed: {e}")))?;
            if out.status.success() {
                return Self::parse(Store::Keychain { service, account }, &out.stdout, directory);
            }
            keychain = Some(format!(
                "macOS keychain item {service:?}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let selected = explicit.is_some();
        nanocode_platform::spawn_blocking(move || {
            if selected
                && !crate::sim::mutated(crate::sim::Mutation::ClaudeCodeLoginSymlinkFollowed)
                && path.is_symlink()
            {
                return Err(unavail(
                    "use the directory containing the original Claude Code login file",
                ));
            }
            let bytes = std::fs::read(&path).map_err(|e| {
                let file = format!("{}: {e}", path.display());
                unavail(match keychain {
                    Some(kc) => {
                        format!("no Claude Code login found ({kc}; {file}); run `claude` to log in")
                    }
                    None if selected => format!("cannot read Claude Code login ({file})"),
                    None => format!("no Claude Code login found ({file}); run `claude` to log in"),
                })
            })?;
            Self::parse(Store::File(path), &bytes, directory)
        })
        .await
        .map_err(|e| unavail(format!("Claude Code login read task failed: {e}")))?
    }

    fn parse(
        store: Store,
        bytes: &[u8],
        directory: PathBuf,
    ) -> Result<Self, ClaudeAuthUnavailable> {
        let document: Value = serde_json::from_slice(bytes)
            .map_err(|e| unavail(format!("invalid Claude Code login: {e}")))?;
        if !document["claudeAiOauth"].is_object() {
            return Err(unavail(
                "Claude Code login has no claudeAiOauth credentials",
            ));
        }
        Ok(Self {
            store,
            document,
            directory,
        })
    }

    fn access(&self) -> Result<(&str, u64), ClaudeAuthUnavailable> {
        let oauth = &self.document["claudeAiOauth"];
        let token = oauth["accessToken"]
            .as_str()
            .ok_or_else(|| unavail("Claude Code login has no access token"))?;
        let expires_at = oauth["expiresAt"]
            .as_u64()
            .ok_or_else(|| unavail("Claude Code login has no expiry"))?;
        Ok((token, expires_at))
    }

    fn usable(&self, rejected: Option<&HeaderValue>) -> Result<bool, ClaudeAuthUnavailable> {
        let (token, exp) = self.access()?;
        let margin = u64::try_from(REFRESH_MARGIN.as_millis()).unwrap_or(u64::MAX);
        let fresh = exp > nanocode_platform::unix_millis().saturating_add(margin);
        let rej = rejected.is_some_and(|r| r.as_bytes() == format!("Bearer {token}").as_bytes());
        Ok(fresh && !rej)
    }

    fn token(&self) -> Result<ClaudeAccessToken, ClaudeAuthUnavailable> {
        let (token, exp) = self.access()?;
        ClaudeAccessToken::new(token, UNIX_EPOCH + Duration::from_millis(exp))
    }

    fn refresh_token(&self) -> Option<&str> {
        self.document["claudeAiOauth"]["refreshToken"]
            .as_str()
            .filter(|t| !t.is_empty())
    }

    async fn save(&self) -> Result<(), ClaudeAuthUnavailable> {
        let bytes = serde_json::to_vec(&self.document).map_err(|e| {
            unavail(format!(
                "cannot encode the refreshed Claude Code login: {e}"
            ))
        })?;
        match &self.store {
            Store::File(path) => write_file(path, &bytes).await,
            Store::Keychain { service, account } => {
                let account = account.as_deref().ok_or_else(|| {
                    unavail("cannot save the refreshed Claude Code login to the macOS keychain because USER is unset")
                })?;
                write_keychain(service, account, &bytes).await?;
                if Self::load(None).await?.access()?.0 != self.access()?.0 {
                    return Err(unavail(
                        "the macOS keychain did not keep the refreshed Claude Code login",
                    ));
                }
                Ok(())
            }
        }
    }
}

async fn write_file(path: &Path, bytes: &[u8]) -> Result<(), ClaudeAuthUnavailable> {
    let (path, bytes) = (path.to_path_buf(), bytes.to_vec());
    nanocode_platform::spawn_blocking(move || {
        use std::io::Write as _;
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        let tmp = dir.join(format!(
            ".credentials.json.{}.tmp",
            nanocode_platform::uuid_v4()
        ));
        let mut opts = std::fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let res = opts
            .open(&tmp)
            .and_then(|mut f| {
                f.write_all(&bytes)?;
                f.sync_all()
            })
            .and_then(|()| std::fs::rename(&tmp, &path));
        if res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        res.map_err(|e| {
            unavail(format!(
                "cannot save the refreshed Claude Code login to {}: {e}",
                path.display()
            ))
        })
    })
    .await
    .map_err(|e| unavail(format!("Claude Code login save task failed: {e}")))?
}

async fn write_keychain(
    service: &str,
    account: &str,
    bytes: &[u8],
) -> Result<(), ClaudeAuthUnavailable> {
    use nanocode_io::AsyncWriteExt as _;
    let hex = hex_bytes(bytes);
    let command =
        format!("add-generic-password -U -a \"{account}\" -s \"{service}\" -X \"{hex}\"\n");
    let interactive = command.len() <= KEYCHAIN_COMMAND_LIMIT;
    let mut security = Command::new("security");
    if interactive {
        security.arg("-i").stdin(Stdio::piped());
    } else {
        nanocode_trace::warn!(
            target: "nanocode_claude",
            bytes = bytes.len(),
            "the Claude Code login exceeds the security -i command limit; passing it as arguments"
        );
        security
            .args([
                "add-generic-password",
                "-U",
                "-a",
                account,
                "-s",
                service,
                "-X",
                &hex,
            ])
            .stdin(Stdio::null());
    }
    let mut child = security
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| unavail(format!("keychain update failed to start: {e}")))?;
    if interactive {
        child
            .stdin
            .take()
            .ok_or_else(|| unavail("keychain update has no stdin"))?
            .write_all(command.as_bytes())
            .await
            .map_err(|e| unavail(format!("keychain update failed: {e}")))?;
    }
    let out = child
        .wait_with_output()
        .await
        .map_err(|e| unavail(format!("keychain update failed: {e}")))?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() || !stderr.trim().is_empty() {
        return Err(unavail(format!(
            "keychain update of {service:?} failed: {}",
            stderr.trim()
        )));
    }
    Ok(())
}

impl ClaudeCodeLogin {
    async fn current(
        &self,
        rejected: Option<&HeaderValue>,
    ) -> Result<ClaudeAccessToken, ClaudeAuthUnavailable> {
        let login = Login::load(self.directory.as_deref()).await?;
        if login.usable(rejected)? {
            return login.token();
        }
        if self.directory.is_some() && login.refresh_token().is_none() {
            return Err(unavail(
                "Claude Code access token is stale or rejected and has no refresh token",
            ));
        }
        let (refresh, directory, rejected) = (self.clone(), login.directory, rejected.cloned());
        nanocode_platform::spawn_task(
            async move { refresh.refresh(&directory, rejected.as_ref()).await }.in_current_span(),
        )
        .await
        .map_err(|e| unavail(format!("Claude Code login refresh task failed: {e}")))?
    }

    async fn refresh(
        &self,
        dir: &Path,
        rejected: Option<&HeaderValue>,
    ) -> Result<ClaudeAccessToken, ClaudeAuthUnavailable> {
        let path = dir.join(CLAIM_FILE);
        let claim = Claim::new(path.clone(), CLAIM_LIFETIME);
        let started = nanocode_platform::now();
        loop {
            match claim.take().await.map_err(|e| {
                unavail(format!(
                    "cannot claim {} for the Claude Code login refresh: {e}",
                    path.display()
                ))
            })? {
                Claimed::Won(rev) => {
                    let res = self.refresh_claimed(rejected).await;
                    if let Err(error) = claim.release(rev).await {
                        nanocode_trace::warn!(
                            target: "nanocode_claude",
                            %error,
                            "Claude Code login refresh claim release failed; it lapses at its expiry"
                        );
                    }
                    return res;
                }
                Claimed::Busy if nanocode_platform::elapsed(started) >= CLAIM_LIFETIME => {
                    return Err(unavail(format!(
                        "another process held {} past its lifetime",
                        path.display()
                    )));
                }
                Claimed::Busy => nanocode_platform::sleep(CLAIM_POLL).await,
            }
        }
    }

    async fn refresh_claimed(
        &self,
        rejected: Option<&HeaderValue>,
    ) -> Result<ClaudeAccessToken, ClaudeAuthUnavailable> {
        let mut login = Login::load(self.directory.as_deref()).await?;
        if login.usable(rejected)? {
            nanocode_trace::info!(target: "nanocode_claude", "reused a Claude Code login refreshed by another process");
            return login.token();
        }
        self.exchange(&mut login).await?;
        login.save().await?;
        nanocode_trace::info!(target: "nanocode_claude", "refreshed the Claude Code login");
        login.token()
    }

    async fn exchange(&self, login: &mut Login) -> Result<(), ClaudeAuthUnavailable> {
        let oauth = &login.document["claudeAiOauth"];
        let refresh = login
            .refresh_token()
            .ok_or_else(|| unavail("Claude Code login expired and has no refresh token; run `claude` to log in again"))?
            .to_owned();
        let mut body = json!({
            "grant_type": "refresh_token",
            "refresh_token": refresh,
            "client_id": oauth["clientId"].as_str().unwrap_or(CLIENT_ID),
        });
        if let Some(scopes) = oauth["scopes"].as_array() {
            let scopes = scopes
                .iter()
                .map(|s| {
                    s.as_str()
                        .ok_or_else(|| unavail("Claude Code login scopes must be strings"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            if !scopes.is_empty() {
                body["scope"] = Value::String(scopes.join(" "));
            }
        }
        let resp = self
            .http
            .post(TOKEN_URL)
            .header("content-type", "application/json")
            .timeout(REFRESH_TIMEOUT)
            .body(body.to_string())
            .send()
            .await
            .map(nanocode_http::decode_response)
            .map_err(|e| {
                unavail(format!(
                    "Claude Code login refresh could not reach {TOKEN_URL}: {}",
                    e.without_url()
                ))
            })?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| {
            unavail(format!(
                "Claude Code login refresh response failed: {}",
                e.without_url()
            ))
        })?;
        let reply: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if !status.is_success() {
            let err = reply["error"].as_str().unwrap_or("unknown_error");
            let desc = reply["error_description"]
                .as_str()
                .map_or_else(String::new, |d| format!(": {d}"));
            return Err(unavail(format!(
                "Claude Code login refresh was rejected with HTTP {} ({err}{desc}); run `claude` to log in again",
                status.as_u16()
            )));
        }
        let access = reply["access_token"]
            .as_str()
            .filter(|t| !t.is_empty())
            .ok_or_else(|| unavail("Claude Code login refresh response has no access_token"))?;
        let expires_in = reply["expires_in"]
            .as_u64()
            .ok_or_else(|| unavail("Claude Code login refresh response has no expires_in"))?;
        let now = nanocode_platform::unix_millis();
        let oauth = login.document["claudeAiOauth"]
            .as_object_mut()
            .ok_or_else(|| unavail("Claude Code login has no claudeAiOauth credentials"))?;
        oauth.insert("accessToken".into(), Value::String(access.to_owned()));
        if let Some(rot) = reply["refresh_token"].as_str().filter(|t| !t.is_empty()) {
            oauth.insert("refreshToken".into(), Value::String(rot.to_owned()));
        }
        oauth.insert(
            "expiresAt".into(),
            json!(now.saturating_add(expires_in.saturating_mul(1000))),
        );
        if let Some(secs) = reply["refresh_token_expires_in"].as_u64() {
            oauth.insert(
                "refreshTokenExpiresAt".into(),
                json!(now.saturating_add(secs.saturating_mul(1000))),
            );
        }
        if let Some(scope) = reply["scope"].as_str() {
            oauth.insert(
                "scopes".into(),
                Value::Array(
                    scope
                        .split_whitespace()
                        .map(|s| Value::String(s.to_owned()))
                        .collect(),
                ),
            );
        }
        Ok(())
    }
}

impl ClaudeTokenSource for ClaudeCodeLogin {
    fn refresh(&self) -> ClaudeAuthFuture<'_, Result<ClaudeAccessToken, ClaudeAuthUnavailable>> {
        Box::pin(self.current(None))
    }
    fn refresh_rejected<'a>(
        &'a self,
        rejected: &'a HeaderValue,
    ) -> ClaudeAuthFuture<'a, Result<Option<ClaudeAccessToken>, ClaudeAuthUnavailable>> {
        Box::pin(async move { self.current(Some(rejected)).await.map(Some) })
    }
}

impl ClaudeClient {
    pub fn with_api_key(endpoint: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self::new(Self::http_client(), endpoint, api_key)
    }
    pub fn subscription_in(path: impl Into<PathBuf>) -> Self {
        let http = Self::http_client();
        let dir = path.into();
        let login = signed_in(&http, Some(&dir));
        Self::subscription(http, login)
    }
    pub fn subscription_or_key(api_key: &str) -> Result<Self, ClaudeAuthUnavailable> {
        let http = Self::http_client();
        let login = Arc::new(crate::ClaudeAuthOrKey::new(
            signed_in(&http, None),
            Some(api_key),
        )?);
        Ok(Self::subscription(http, login))
    }
}

fn signed_in(
    http: &nanocode_http::Client,
    directory: Option<&Path>,
) -> Arc<crate::home::HomeFirst> {
    let login = ClaudeCodeLogin {
        http: http.clone(),
        directory: directory.map(Path::to_path_buf),
    };
    let cc = Arc::new(RefreshingClaudeAuth::new(Arc::new(login), REFRESH_MARGIN));
    Arc::new(crate::home::HomeFirst::new(directory, cc))
}

impl Default for ClaudeClient {
    fn default() -> Self {
        let http = Self::http_client();
        let login = signed_in(&http, None);
        Self::subscription(http, login)
    }
}
