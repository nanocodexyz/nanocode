use std::{
    collections::BTreeMap,
    future::Future,
    io,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use nanocode_credential_pool::{UNHINTED_COOLDOWN, is_account_name};
use nanocode_executor::{TcpListener, TcpStream};
use nanocode_http::types::header::HeaderMap;
use nanocode_io::{AsyncReadExt as _, AsyncWriteExt as _};
use nanocode_platform::Revisioned;
use nanocode_sync::Atom;
use serde::{Deserialize, Serialize};

use crate::{
    ClaudeAuthFuture, ClaudeAuthPool, ClaudeAuthProvider, ClaudeAuthUnavailable,
    sim::{Mutation, mutated},
    subscription::{
        ClaudeLoginMode, ClaudeSubscription, ClaudeSubscriptionCommit, ClaudeSubscriptionConfig,
        ClaudeSubscriptionError as SubErr, ClaudeSubscriptionHost,
        ClaudeSubscriptionHostError as HostErr, ClaudeSubscriptionHttpRequest,
        ClaudeSubscriptionHttpResponse, ClaudeSubscriptionStatus, ClaudeSubscriptionStoreValue,
        now,
    },
};

const FILE: &str = "claude.json";
const KEY: &str = "claude";
const ACCOUNT_PREFIX: &str = "claude/";
const CALLBACK_PATH: &str = "/callback";
const MAX_CALLBACK_BYTES: usize = 16 * 1024;
const SIGNED_IN: &str = "<!doctype html><title>nanocode</title><p>Signed in to Claude. You can close this tab and return to nanocode.</p>";
const FAILED: &str = "<!doctype html><title>nanocode</title><p>Claude sign-in failed. Return to nanocode for details.</p>";

#[derive(Default, Deserialize, Serialize)]
struct Entry {
    revision: u64,
    payload: Option<String>,
}

struct HomeHost {
    path: PathBuf,
    http: nanocode_http::Client,
    explicit: bool,
}

impl HomeHost {
    fn store(path: &Path, explicit: bool) -> io::Result<Revisioned> {
        let store = Revisioned::new(path);
        if explicit && !mutated(Mutation::LoginReloadSymlinkFollowed) {
            Self::check_links(path, store.current()?)?;
        }
        Ok(store)
    }
    fn check_links(path: &Path, current: u64) -> io::Result<()> {
        if path.is_symlink()
            || (current != 0 && path.with_added_extension(current.to_string()).is_symlink())
        {
            return Err(io::Error::other(
                "use the directory containing the original Claude login files",
            ));
        }
        Ok(())
    }
    fn parse(bytes: Option<&[u8]>) -> io::Result<BTreeMap<String, Entry>> {
        bytes.map_or_else(
            || Ok(BTreeMap::new()),
            |b| serde_json::from_slice(b).map_err(io::Error::other),
        )
    }
    fn swap(
        path: &Path,
        explicit: bool,
        key: &str,
        expected: u64,
        payload: &str,
    ) -> io::Result<ClaudeSubscriptionCommit> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Self::store(path, explicit)?.update(|bytes| {
            let mut entries = Self::parse(bytes)?;
            let current = entries.get(key).map_or(0, |e| e.revision);
            if current != expected {
                return Ok((None, ClaudeSubscriptionCommit::Conflict(current)));
            }
            let revision = expected.saturating_add(1);
            entries.insert(
                key.to_owned(),
                Entry {
                    revision,
                    payload: Some(payload.to_owned()),
                },
            );
            let bytes = serde_json::to_vec(&entries).map_err(io::Error::other)?;
            Ok((Some(bytes), ClaudeSubscriptionCommit::Committed(revision)))
        })
    }
    fn home() -> Result<Arc<Self>, SubErr> {
        let home = nanocode_home::AgentHome::from_env().map_err(|_| SubErr::Host)?;
        Ok(Self::in_directory(home.nanocode_home(), false))
    }
    fn in_directory(dir: &Path, explicit: bool) -> Arc<Self> {
        nanocode_tls::install_default_rustls_crypto_provider();
        Arc::new(Self {
            path: dir.join(FILE),
            http: nanocode_http::client(),
            explicit,
        })
    }
    fn signed_in_keys(
        path: &Path,
        known: Option<u64>,
        explicit: bool,
    ) -> io::Result<Option<(u64, Vec<String>)>> {
        let rev = Revisioned::new(path);
        let cur = rev.current()?;
        if explicit && !mutated(Mutation::ExplicitLoginSymlinkFollowed) {
            Self::check_links(path, cur)?;
        }
        if known == Some(cur) {
            return Ok(None);
        }
        let read = rev.read()?;
        let keys = Self::parse(read.bytes.as_deref())?
            .into_iter()
            .filter(|(k, e)| e.payload.is_some() && (k == KEY || k.starts_with(ACCOUNT_PREFIX)))
            .map(|(k, _)| k)
            .collect();
        Ok(Some((read.number, keys)))
    }
    fn subscription(self: &Arc<Self>, key: String) -> Result<ClaudeSubscription, SubErr> {
        ClaudeSubscription::new(
            Arc::clone(self) as Arc<dyn ClaudeSubscriptionHost>,
            key,
            ClaudeSubscriptionConfig::default(),
        )
    }
}

impl ClaudeSubscriptionHost for HomeHost {
    fn load<'a>(
        &'a self,
        key: &'a str,
    ) -> ClaudeAuthFuture<'a, Result<ClaudeSubscriptionStoreValue, HostErr>> {
        let (path, explicit) = (self.path.clone(), self.explicit);
        Box::pin(async move {
            let mut entries = nanocode_platform::spawn_blocking(move || {
                Self::parse(Self::store(&path, explicit)?.read()?.bytes.as_deref())
            })
            .await
            .map_err(|_| HostErr)?
            .map_err(|_| HostErr)?;
            Ok(entries
                .remove(key)
                .map_or_else(ClaudeSubscriptionStoreValue::default, |e| {
                    ClaudeSubscriptionStoreValue {
                        revision: e.revision,
                        payload: e.payload,
                    }
                }))
        })
    }
    fn compare_and_swap<'a>(
        &'a self,
        key: &'a str,
        expected_revision: u64,
        payload: &'a str,
    ) -> ClaudeAuthFuture<'a, Result<ClaudeSubscriptionCommit, HostErr>> {
        let (path, key, payload, explicit) = (
            self.path.clone(),
            key.to_owned(),
            payload.to_owned(),
            self.explicit,
        );
        Box::pin(async move {
            nanocode_platform::spawn_blocking(move || {
                Self::swap(&path, explicit, &key, expected_revision, &payload)
            })
            .await
            .map_err(|_| HostErr)?
            .map_err(|_| HostErr)
        })
    }
    fn request(
        &self,
        req: ClaudeSubscriptionHttpRequest,
    ) -> ClaudeAuthFuture<'_, Result<ClaudeSubscriptionHttpResponse, HostErr>> {
        Box::pin(async move {
            let method =
                nanocode_http::Method::from_bytes(req.method().as_bytes()).map_err(|_| HostErr)?;
            let mut b = self
                .http
                .request(method, req.url())
                .headers(req.headers().clone())
                .timeout(Duration::from_millis(req.timeout_millis()));
            if !req.body().is_empty() {
                b = b
                    .header(nanocode_http::header::CONTENT_TYPE, req.content_type())
                    .body(req.body().to_owned());
            }
            let resp = b
                .send()
                .await
                .map(nanocode_http::decode_flate_response)
                .map_err(|_| HostErr)?;
            let status = resp.status().as_u16();
            let body = resp.bytes().await.map_err(|_| HostErr)?;
            if body.len() > req.max_response_bytes() {
                return Err(HostErr);
            }
            Ok(ClaudeSubscriptionHttpResponse {
                status,
                body: String::from_utf8_lossy(&body).into_owned(),
            })
        })
    }
}

impl ClaudeSubscription {
    pub fn home() -> Result<Self, SubErr> {
        HomeHost::home()?.subscription(KEY.to_owned())
    }
    pub fn home_account(name: &str) -> Result<Self, SubErr> {
        if !is_account_name(name) {
            return Err(SubErr::Invalid);
        }
        HomeHost::home()?.subscription(format!("{ACCOUNT_PREFIX}{name}"))
    }
}

pub struct ClaudeHomeLogin {
    subscription: ClaudeSubscription,
    callback: Option<LoopbackCallback>,
    authorization_url: String,
    expires_at: u64,
}

struct LoopbackCallback {
    listener: TcpListener,
    origin: String,
}

enum Received {
    Browser(TcpStream, String),
    Pasted(String),
}

#[inline(never)]
fn start_login(
    subscription: ClaudeSubscription,
    paste_fallback: bool,
) -> ClaudeAuthFuture<'static, Result<ClaudeHomeLogin, SubErr>> {
    Box::pin(async move {
        let callback = match TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await {
            Ok(listener) => {
                let port = listener.local_addr().map_err(|_| SubErr::Host)?.port();
                Some(LoopbackCallback {
                    listener,
                    origin: format!("http://localhost:{port}"),
                })
            }
            Err(_) if paste_fallback => None,
            Err(_) => return Err(SubErr::Host),
        };
        let mode = match &callback {
            Some(cb) => ClaudeLoginMode::Callback {
                redirect_uri: format!("{}{CALLBACK_PATH}", cb.origin),
            },
            None => ClaudeLoginMode::Manual,
        };
        let login = subscription.begin_login(mode).await?;
        Ok(ClaudeHomeLogin {
            subscription,
            callback,
            authorization_url: login.authorization_url,
            expires_at: login.expires_at,
        })
    })
}

#[inline(never)]
fn complete_login<'a>(
    this: ClaudeHomeLogin,
    pasted: ClaudeAuthFuture<'a, Option<String>>,
) -> ClaudeAuthFuture<'a, Result<ClaudeSubscriptionStatus, SubErr>> {
    Box::pin(async move {
        let remaining = Duration::from_millis(this.expires_at.saturating_sub(now()));
        let recv = nanocode_platform::timeout(remaining, async {
            nanocode_sync::select! {
                cb = receive_browser(this.callback.as_ref()) => cb,
                Some(url) = pasted => Ok(Received::Pasted(url)),
            }
        })
        .await
        .map_err(|_| SubErr::LoginRequired)?
        .map_err(|_| SubErr::Host)?;
        match recv {
            Received::Browser(mut stream, url) => {
                let res = this.subscription.complete_login(&url).await;
                reply(
                    &mut stream,
                    200,
                    if res.is_ok() { SIGNED_IN } else { FAILED },
                )
                .await;
                res
            }
            Received::Pasted(url) => this.subscription.complete_login(&url).await,
        }
    })
}

async fn receive_browser(loopback: Option<&LoopbackCallback>) -> io::Result<Received> {
    let Some(lb) = loopback else {
        return std::future::pending().await;
    };
    let (stream, target) = callback(&lb.listener).await?;
    Ok(Received::Browser(stream, format!("{}{target}", lb.origin)))
}

impl ClaudeHomeLogin {
    pub async fn start() -> Result<Self, SubErr> {
        start_login(ClaudeSubscription::home()?, false).await
    }
    pub async fn start_with_paste_fallback() -> Result<Self, SubErr> {
        start_login(ClaudeSubscription::home()?, true).await
    }
    pub async fn start_account_with_paste_fallback(name: &str) -> Result<Self, SubErr> {
        start_login(ClaudeSubscription::home_account(name)?, true).await
    }
    pub fn requires_paste(&self) -> bool {
        self.callback.is_none()
    }
    #[must_use]
    pub fn authorization_url(&self) -> &str {
        &self.authorization_url
    }
    pub async fn complete(self) -> Result<ClaudeSubscriptionStatus, SubErr> {
        if self.requires_paste() {
            return Err(SubErr::Host);
        }
        self.complete_with_paste(std::future::pending()).await
    }
    pub async fn complete_with_paste(
        self,
        pasted: impl Future<Output = Option<String>> + Send,
    ) -> Result<ClaudeSubscriptionStatus, SubErr> {
        complete_login(self, Box::pin(pasted)).await
    }
}

async fn callback(listener: &TcpListener) -> io::Result<(TcpStream, String)> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        let mut req = Vec::new();
        let mut buf = [0; 2048];
        while !req.windows(4).any(|w| w == b"\r\n\r\n") && req.len() < MAX_CALLBACK_BYTES {
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            req.extend_from_slice(&buf[..n]);
        }
        let target = String::from_utf8_lossy(&req)
            .lines()
            .next()
            .and_then(|l| l.strip_prefix("GET "))
            .and_then(|r| r.split(' ').next())
            .unwrap_or_default()
            .to_owned();
        if target.split('?').next() == Some(CALLBACK_PATH) {
            return Ok((stream, target));
        }
        reply(&mut stream, 404, "").await;
    }
}

async fn reply(stream: &mut TcpStream, status: u16, body: &str) {
    let reason = if status == 200 { "OK" } else { "Not Found" };
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    drop(stream.write_all(resp.as_bytes()).await);
    drop(stream.shutdown().await);
}

struct HomeAccount(ClaudeSubscription);

impl ClaudeAuthProvider for HomeAccount {
    fn headers(&self) -> ClaudeAuthFuture<'_, Result<HeaderMap, ClaudeAuthUnavailable>> {
        Box::pin(async move {
            self.0
                .ready_headers()
                .await
                .unwrap_or(Err(SubErr::LoginRequired))
                .map_err(|e| ClaudeAuthUnavailable::new(e.to_string()))
        })
    }
    fn recover_unauthorized<'a>(
        &'a self,
        rejected: &'a HeaderMap,
    ) -> ClaudeAuthFuture<'a, Result<bool, ClaudeAuthUnavailable>> {
        self.0.recover_unauthorized(rejected)
    }
}

struct HomeMembers {
    keys: Vec<String>,
    subscriptions: Vec<ClaudeSubscription>,
    pool: ClaudeAuthPool,
}

impl HomeMembers {
    fn new(host: &Arc<HomeHost>, keys: Vec<String>) -> Result<Self, ClaudeAuthUnavailable> {
        let subscriptions = keys
            .iter()
            .map(|k| {
                host.subscription(k.clone())
                    .map_err(|e| ClaudeAuthUnavailable::new(format!("{k}: {e}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let members = subscriptions
            .iter()
            .map(|s| Arc::new(HomeAccount(s.clone())) as Arc<dyn ClaudeAuthProvider>)
            .collect();
        Ok(Self {
            keys,
            subscriptions,
            pool: ClaudeAuthPool::new(members, UNHINTED_COOLDOWN)?,
        })
    }
    async fn signed_in(&self) -> bool {
        for sub in &self.subscriptions {
            if matches!(
                sub.status().await,
                Ok(ClaudeSubscriptionStatus::Authenticated { .. })
            ) {
                return true;
            }
        }
        false
    }
}

#[derive(Default)]
struct HomeAccounts {
    revision: Option<u64>,
    members: Option<Arc<HomeMembers>>,
}

pub(crate) struct HomeFirst {
    home: Option<Arc<HomeHost>>,
    accounts: Atom<HomeAccounts>,
    fallback: Arc<dyn ClaudeAuthProvider>,
    explicit: bool,
}

impl HomeFirst {
    pub(crate) fn new(dir: Option<&Path>, fallback: Arc<dyn ClaudeAuthProvider>) -> Self {
        Self {
            home: match dir {
                Some(d) => Some(HomeHost::in_directory(d, true)),
                None => HomeHost::home().ok(),
            },
            accounts: Atom::default(),
            fallback,
            explicit: dir.is_some(),
        }
    }
    async fn members(&self) -> Result<Option<Arc<HomeMembers>>, ClaudeAuthUnavailable> {
        let cur = self.accounts.get();
        let Some(host) = &self.home else {
            return Ok(None);
        };
        let (path, known, explicit) = (host.path.clone(), cur.revision, self.explicit);
        let scanned = nanocode_platform::spawn_blocking(move || {
            HomeHost::signed_in_keys(&path, known, explicit)
        })
        .await
        .map_err(|e| ClaudeAuthUnavailable::new(e.to_string()))?
        .map_err(|e| {
            ClaudeAuthUnavailable::new(format!("{} is unreadable: {e}", host.path.display()))
        })?;
        let Some((rev, keys)) = scanned else {
            return Ok(cur.members.clone());
        };
        let members = match &cur.members {
            _ if keys.is_empty() => None,
            Some(m) if m.keys == keys => Some(Arc::clone(m)),
            _ => Some(Arc::new(HomeMembers::new(host, keys)?)),
        };
        self.accounts.set(HomeAccounts {
            revision: Some(rev),
            members: members.clone(),
        });
        Ok(members)
    }
    fn issuer(&self, rejected: &HeaderMap) -> Option<Arc<HomeMembers>> {
        self.accounts
            .get()
            .members
            .clone()
            .filter(|m| m.pool.member_of(rejected).is_some())
    }
}

impl ClaudeAuthProvider for HomeFirst {
    fn headers(&self) -> ClaudeAuthFuture<'_, Result<HeaderMap, ClaudeAuthUnavailable>> {
        Box::pin(async move {
            if let Some(m) = self.members().await? {
                match m.pool.headers().await {
                    Ok(h) => return Ok(h),
                    Err(e) if m.signed_in().await => return Err(e),
                    Err(_) => {}
                }
            }
            let res = self.fallback.headers().await;
            if self.explicit {
                return res;
            }
            res.map_err(|e| {
                ClaudeAuthUnavailable::new(format!(
                    "{}; sign in with /login claude or set ANTHROPIC_API_KEY",
                    e.reason()
                ))
            })
        })
    }
    fn recover_unauthorized<'a>(
        &'a self,
        rejected: &'a HeaderMap,
    ) -> ClaudeAuthFuture<'a, Result<bool, ClaudeAuthUnavailable>> {
        Box::pin(async move {
            match self.issuer(rejected) {
                Some(m) => m.pool.recover_unauthorized(rejected).await,
                None => self.fallback.recover_unauthorized(rejected).await,
            }
        })
    }
    fn recover_throttled<'a>(
        &'a self,
        rejected: &'a HeaderMap,
        response: &'a HeaderMap,
    ) -> ClaudeAuthFuture<'a, Result<bool, ClaudeAuthUnavailable>> {
        Box::pin(async move {
            match self.issuer(rejected) {
                Some(m) => m.pool.recover_throttled(rejected, response).await,
                None => self.fallback.recover_throttled(rejected, response).await,
            }
        })
    }
}
