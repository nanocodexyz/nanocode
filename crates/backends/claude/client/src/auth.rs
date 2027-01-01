use std::{sync::Arc, time::Duration};

use nanocode_credential_pool::{Credential, CredentialFuture, Pool};
use nanocode_http::types::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use nanocode_platform::SystemTime;
use nanocode_sync::{Atom, SingleFlight, SwapOption};

use crate::{ClaudeAuthFuture, ClaudeAuthProvider, ClaudeAuthUnavailable};

const STALE_REFRESH: &str =
    "the refreshed Claude access token is already expired or within its refresh margin";
const UNIFIED_RESET: &str = "anthropic-ratelimit-unified-reset";

pub(crate) fn api_key_headers(key: &str) -> Result<HeaderMap, ClaudeAuthUnavailable> {
    let mut value = HeaderValue::from_str(key).map_err(|_| {
        ClaudeAuthUnavailable::new("the Claude API key is not a valid HTTP header value")
    })?;
    value.set_sensitive(true);
    let mut headers = HeaderMap::new();
    headers.insert("x-api-key", value);
    Ok(headers)
}

pub(crate) fn credential(headers: &HeaderMap) -> Option<&HeaderValue> {
    headers
        .get(AUTHORIZATION)
        .or_else(|| headers.get("x-api-key"))
        .filter(|v| !v.is_empty())
}

pub(crate) fn throttle_wait(response: &HeaderMap) -> Option<Duration> {
    let reset = response
        .get(UNIFIED_RESET)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .and_then(|secs| {
            (nanocode_platform::UNIX_EPOCH + Duration::from_secs(secs))
                .duration_since(nanocode_platform::system_time())
                .ok()
        })
        .filter(|w| !w.is_zero());
    crate::retry_after(response).max(reset)
}

pub struct ClaudeAccessToken {
    authorization: HeaderValue,
    expires_at: SystemTime,
}

impl ClaudeAccessToken {
    pub fn new(
        token: impl AsRef<str>,
        expires_at: SystemTime,
    ) -> Result<Self, ClaudeAuthUnavailable> {
        let token = token.as_ref();
        if token.is_empty()
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b))
        {
            return Err(ClaudeAuthUnavailable::new(
                "the Claude access token is empty or contains characters outside the OAuth token alphabet",
            ));
        }
        let mut authorization =
            HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| {
                ClaudeAuthUnavailable::new(
                    "the Claude access token is not a valid HTTP header value",
                )
            })?;
        authorization.set_sensitive(true);
        Ok(Self {
            authorization,
            expires_at,
        })
    }

    pub(crate) fn usable(&self, refresh_margin: Duration) -> bool {
        self.expires_at
            .duration_since(nanocode_platform::system_time())
            .is_ok_and(|rem| rem > refresh_margin)
    }

    fn headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, self.authorization.clone());
        headers
    }
}

pub trait ClaudeTokenSource: Send + Sync {
    fn refresh(&self) -> ClaudeAuthFuture<'_, Result<ClaudeAccessToken, ClaudeAuthUnavailable>>;

    fn refresh_rejected<'a>(
        &'a self,
        _rejected: &'a HeaderValue,
    ) -> ClaudeAuthFuture<'a, Result<Option<ClaudeAccessToken>, ClaudeAuthUnavailable>> {
        Box::pin(async { Ok(None) })
    }
}

pub struct RefreshingClaudeAuth {
    source: Arc<dyn ClaudeTokenSource>,
    refresh_margin: Duration,
    token: Arc<SwapOption<ClaudeAccessToken>>,
    refreshing: SingleFlight<Result<(), String>>,
}

impl RefreshingClaudeAuth {
    pub fn new(source: Arc<dyn ClaudeTokenSource>, refresh_margin: Duration) -> Self {
        Self {
            source,
            refresh_margin,
            token: Arc::default(),
            refreshing: SingleFlight::default(),
        }
    }

    async fn run_refresh(
        &self,
        rejected: Option<HeaderValue>,
    ) -> Result<(), ClaudeAuthUnavailable> {
        let (source, cache, margin) = (
            Arc::clone(&self.source),
            Arc::clone(&self.token),
            self.refresh_margin,
        );
        self.refreshing
            .run(|| async move {
                let next = match &rejected {
                    Some(rej) => source.refresh_rejected(rej).await,
                    None => source.refresh().await.map(Some),
                }
                .map_err(|e| e.reason().to_owned())?;
                if let Some(token) = next {
                    if !token.usable(margin) {
                        return Err(STALE_REFRESH.to_owned());
                    }
                    cache.store(Some(Arc::new(token)));
                }
                Ok(())
            })
            .await
            .map_err(ClaudeAuthUnavailable::new)
    }
}

impl ClaudeAuthProvider for RefreshingClaudeAuth {
    fn headers(&self) -> ClaudeAuthFuture<'_, Result<HeaderMap, ClaudeAuthUnavailable>> {
        Box::pin(async move {
            loop {
                if let Some(token) = self
                    .token
                    .load()
                    .as_ref()
                    .filter(|t| t.usable(self.refresh_margin))
                {
                    return Ok(token.headers());
                }
                self.run_refresh(None).await?;
            }
        })
    }

    fn recover_unauthorized<'a>(
        &'a self,
        rejected: &'a HeaderMap,
    ) -> ClaudeAuthFuture<'a, Result<bool, ClaudeAuthUnavailable>> {
        Box::pin(async move {
            let rejected = rejected.get(AUTHORIZATION).cloned();
            self.token.rcu(|cached| match cached {
                Some(t) if rejected.as_ref() == Some(&t.authorization) => None,
                other => other.clone(),
            });
            if let Some(rejected) = rejected {
                self.run_refresh(Some(rejected)).await?;
            }
            Ok(true)
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClaudeFall {
    pub key: bool,
    pub switched: bool,
}

#[derive(Clone, Copy)]
enum Signing {
    First,
    Key(Option<SystemTime>),
}

type Fell = Arc<dyn Fn(&ClaudeAuthUnavailable, ClaudeFall) + Send + Sync>;

pub struct ClaudeAuthOrKey {
    first: Arc<dyn ClaudeAuthProvider>,
    key: Option<HeaderMap>,
    back_after: Option<Duration>,
    signing: Atom<Signing>,
    fell: Option<Fell>,
}

impl ClaudeAuthOrKey {
    pub fn new(
        first: Arc<dyn ClaudeAuthProvider>,
        key: Option<&str>,
    ) -> Result<Self, ClaudeAuthUnavailable> {
        Ok(Self {
            first,
            key: key.map(api_key_headers).transpose()?,
            back_after: None,
            signing: Atom::new(Signing::First),
            fell: None,
        })
    }

    #[must_use]
    pub const fn back_after(mut self, after: Duration) -> Self {
        self.back_after = Some(after);
        self
    }

    #[must_use]
    pub fn on_fall(
        mut self,
        fell: impl Fn(&ClaudeAuthUnavailable, ClaudeFall) + Send + Sync + 'static,
    ) -> Self {
        self.fell = Some(Arc::new(fell));
        self
    }

    fn on_key(signing: Signing) -> bool {
        match signing {
            Signing::First => false,
            Signing::Key(None) => true,
            Signing::Key(Some(until)) => nanocode_platform::system_time() < until,
        }
    }

    fn fall(&self, error: &ClaudeAuthUnavailable) -> Option<HeaderMap> {
        let key = self.key.clone();
        let switched = key.is_some() && {
            let until = self
                .back_after
                .map(|after| nanocode_platform::system_time() + after);
            self.signing.update(|s| {
                let switched = !Self::on_key(*s);
                *s = Signing::Key(until);
                switched
            })
        };
        if let Some(fell) = &self.fell {
            fell(
                error,
                ClaudeFall {
                    key: key.is_some(),
                    switched,
                },
            );
        }
        key
    }
}

impl ClaudeAuthProvider for ClaudeAuthOrKey {
    fn headers(&self) -> ClaudeAuthFuture<'_, Result<HeaderMap, ClaudeAuthUnavailable>> {
        Box::pin(async move {
            if Self::on_key(*self.signing.get())
                && let Some(key) = &self.key
            {
                return Ok(key.clone());
            }
            match self.first.headers().await {
                Ok(h) => Ok(h),
                Err(e) => self.fall(&e).ok_or(e),
            }
        })
    }

    fn recover_unauthorized<'a>(
        &'a self,
        rejected: &'a HeaderMap,
    ) -> ClaudeAuthFuture<'a, Result<bool, ClaudeAuthUnavailable>> {
        Box::pin(async move {
            if rejected.contains_key("x-api-key") {
                return Ok(false);
            }
            match self.first.recover_unauthorized(rejected).await {
                Ok(r) => Ok(r),
                Err(e) => self.fall(&e).map(|_| true).ok_or(e),
            }
        })
    }

    fn recover_throttled<'a>(
        &'a self,
        rejected: &'a HeaderMap,
        response: &'a HeaderMap,
    ) -> ClaudeAuthFuture<'a, Result<bool, ClaudeAuthUnavailable>> {
        Box::pin(async move {
            if rejected.contains_key("x-api-key") {
                return Ok(false);
            }
            self.first.recover_throttled(rejected, response).await
        })
    }
}

struct Member(Arc<dyn ClaudeAuthProvider>);

impl Credential for Member {
    type Issued = HeaderMap;
    type Error = ClaudeAuthUnavailable;

    fn issue(&self) -> CredentialFuture<'_, Result<HeaderMap, ClaudeAuthUnavailable>> {
        self.0.headers()
    }

    fn fingerprint(issued: &HeaderMap) -> Result<&[u8], ClaudeAuthUnavailable> {
        credential(issued)
            .map(HeaderValue::as_bytes)
            .ok_or_else(|| {
                ClaudeAuthUnavailable::new("a pooled credential issued no credential header")
            })
    }

    fn recover_unauthorized<'a>(
        &'a self,
        rejected: &'a HeaderMap,
    ) -> CredentialFuture<'a, Result<bool, ClaudeAuthUnavailable>> {
        self.0.recover_unauthorized(rejected)
    }
}

pub struct ClaudeAuthPool(Pool<Member>);

impl ClaudeAuthPool {
    pub fn new(
        members: Vec<Arc<dyn ClaudeAuthProvider>>,
        cooldown: Duration,
    ) -> Result<Self, ClaudeAuthUnavailable> {
        Pool::new(members.into_iter().map(Member).collect(), cooldown)
            .map(Self)
            .map_err(|e| ClaudeAuthUnavailable::new(e.to_string()))
    }

    #[must_use]
    pub fn member_of(&self, issued: &HeaderMap) -> Option<usize> {
        self.0.member_of(issued)
    }

    #[must_use]
    pub fn active(&self) -> usize {
        self.0.active()
    }

    #[must_use]
    pub fn order(&self) -> Vec<usize> {
        self.0.order()
    }
}

impl ClaudeAuthProvider for ClaudeAuthPool {
    fn headers(&self) -> ClaudeAuthFuture<'_, Result<HeaderMap, ClaudeAuthUnavailable>> {
        Box::pin(async move {
            self.0
                .issue()
                .await
                .map_err(|e| ClaudeAuthUnavailable::new(e.to_string()))
        })
    }

    fn recover_unauthorized<'a>(
        &'a self,
        rejected: &'a HeaderMap,
    ) -> ClaudeAuthFuture<'a, Result<bool, ClaudeAuthUnavailable>> {
        Box::pin(self.0.recover_unauthorized(rejected))
    }

    fn recover_throttled<'a>(
        &'a self,
        rejected: &'a HeaderMap,
        response: &'a HeaderMap,
    ) -> ClaudeAuthFuture<'a, Result<bool, ClaudeAuthUnavailable>> {
        let rotated = self.0.throttled(rejected, throttle_wait(response));
        Box::pin(async move { Ok(rotated) })
    }
}
