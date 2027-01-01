use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, LazyLock, Weak},
    time::Duration,
};

use nanocode_mcp::oauth::{TokenError, TokenResponse};
use nanocode_platform::timeout;
use nanocode_sync::{SingleFlight, Swap};

use super::{McpOAuthCredentials, OAuthRuntime, expires_at_from, now_millis};

const REFRESH_SKEW_MILLIS: u64 = 30_000;
const REFRESH_LOCK_TIMEOUT: Duration = Duration::from_secs(60);
const REFRESH_REQUEST_TIMEOUT: Duration = Duration::from_secs(45);

type Refresh = SingleFlight<Result<(), String>>;
static REFRESHES: LazyLock<Swap<HashMap<String, Weak<Refresh>>>> = LazyLock::new(Swap::default);

fn refresh_for(key: &str) -> Arc<Refresh> {
    let mut refresh = None;
    REFRESHES.rcu(|refreshes| {
        let mut next: HashMap<_, _> = refreshes
            .iter()
            .filter(|(_, r)| r.strong_count() > 0)
            .map(|(k, r)| (k.clone(), r.clone()))
            .collect();
        let current = next
            .get(key)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| Arc::new(Refresh::default()));
        next.insert(key.to_owned(), Arc::downgrade(&current));
        refresh = Some(current);
        next
    });
    refresh.unwrap_or_default()
}

impl McpOAuthCredentials {
    fn expired(&self) -> bool {
        self.expires_at_millis
            .is_some_and(|exp| now_millis() >= exp)
    }

    fn needs_refresh(&self) -> bool {
        self.expires_at_millis
            .is_some_and(|exp| now_millis().saturating_add(REFRESH_SKEW_MILLIS) >= exp)
    }

    fn from_refresh_response(client_id: String, response: &TokenResponse, previous: &Self) -> Self {
        Self {
            client_id,
            access_token: response.access_token.clone(),
            expires_at_millis: expires_at_from(response.expires_in),
            refresh_token: response
                .refresh_token
                .clone()
                .or_else(|| previous.refresh_token.clone()),
            scopes: response.scopes().unwrap_or_else(|| previous.scopes.clone()),
            ..previous.clone()
        }
    }
}

impl OAuthRuntime {
    pub fn refresh_if_needed<'call>(
        self: &'call Arc<Self>,
    ) -> nanocode_sync::future::BoxFuture<'call, Result<(), String>> {
        Box::pin(async move {
            let needed = self.credentials.load().as_ref().is_none_or(|c| {
                c.needs_refresh() && (c.expired() || !self.settled_on(&c.access_token))
            });
            if needed {
                self.spawn_refresh("expiry", None).await
            } else {
                Ok(())
            }
        })
    }

    fn settled_on(&self, access_token: &str) -> bool {
        self.settled
            .load()
            .as_deref()
            .is_some_and(|s| s == access_token)
    }

    pub async fn refresh_after_rejection(
        self: &Arc<Self>,
        rejected_access_token: &str,
    ) -> Result<String, String> {
        self.spawn_refresh("rejected", Some(rejected_access_token.to_owned()))
            .await?;
        self.current_access_token().await
    }

    pub async fn refused_after_refresh(&self, access_token: &str) {
        if self
            .credentials
            .load()
            .as_ref()
            .is_some_and(|c| c.access_token == access_token)
        {
            self.require_auth().await;
        }
    }

    pub async fn with_access_token<T, Call, Answer>(
        self: &Arc<Self>,
        mut call: Call,
        refused: impl Fn(&T) -> bool,
    ) -> Result<T, String>
    where
        Call: FnMut(String) -> Answer,
        Answer: Future<Output = T>,
    {
        let token = self.access_token().await?;
        let outcome = call(token.clone()).await;
        if !refused(&outcome) {
            return Ok(outcome);
        }
        let token = self.refresh_after_rejection(&token).await?;
        let outcome = call(token.clone()).await;
        if refused(&outcome) {
            self.refused_after_refresh(&token).await;
        }
        Ok(outcome)
    }

    async fn require_auth(&self) {
        self.store
            .authorization_required(&self.server_name, &self.server_url)
            .await;
    }

    async fn reread_store(&self) -> Result<Option<McpOAuthCredentials>, String> {
        self.store
            .load(&self.server_name, &self.server_url)
            .await
            .map_err(|error| format!("failed to reread authoritative OAuth credentials: {error}"))
    }

    async fn spawn_refresh(
        self: &Arc<Self>,
        reason: &'static str,
        rejected_access_token: Option<String>,
    ) -> Result<(), String> {
        let runtime = Arc::clone(self);
        let store = self.store.refresh_key().map_or_else(
            || format!("{:p}", Arc::as_ptr(&self.store)),
            |k| format!("key:{k}"),
        );
        let refresh = refresh_for(&format!(
            "{store}\0{}\0{}",
            self.server_name, self.server_url
        ));
        refresh
            .run(|| async move {
                let server_name = runtime.server_name.clone();
                nanocode_platform::spawn_task(async move {
                    let result = runtime
                        .refresh_transaction(rejected_access_token.as_deref())
                        .await;
                    if let Err(error) = &result {
                        nanocode_trace::warn!(
                            server = %runtime.server_name,
                            refresh_reason = reason,
                            %error,
                            "MCP OAuth refresh transaction failed"
                        );
                    }
                    result
                })
                .await
                .map_err(|error| {
                    format!("OAuth refresh task failed for MCP server `{server_name}`: {error}")
                })?
            })
            .await?;
        if let Some(latest) = self.reread_store().await? {
            self.credentials.store(Some(Arc::new(latest)));
        }
        Ok(())
    }

    async fn refresh_transaction(&self, rejected_access_token: Option<&str>) -> Result<(), String> {
        let held = self
            .credentials
            .load()
            .as_ref()
            .map(|c| c.access_token.clone());
        let _refresh_lock = timeout(
            REFRESH_LOCK_TIMEOUT,
            self.store.acquire_refresh_lock(&self.server_name, &self.server_url),
        )
        .await
        .map_err(|_| {
            format!(
                "timed out after {REFRESH_LOCK_TIMEOUT:?} waiting for the OAuth refresh lock for `{}`",
                self.server_name
            )
        })??;

        let Some(latest) = self.reread_store().await? else {
            self.credentials.store(None);
            return Err(format!(
                "OAuth credentials for `{}` were removed; authorization required",
                self.server_name
            ));
        };

        let rejected = rejected_access_token.is_some_and(|t| t == latest.access_token);
        let rotated = rejected_access_token.is_none()
            && held.as_deref() != Some(latest.access_token.as_str())
            && !latest.expired();
        if (!latest.needs_refresh() || rotated) && !rejected {
            self.settled
                .store(Some(Arc::new(latest.access_token.clone())));
            self.credentials.store(Some(Arc::new(latest)));
            return Ok(());
        }
        let Some(refresh_token) = latest
            .refresh_token
            .as_deref()
            .filter(|t| !t.trim().is_empty())
        else {
            self.require_auth().await;
            return Err(format!(
                "OAuth credentials for `{}` cannot be refreshed; authorization required",
                self.server_name
            ));
        };

        self.credentials.store(Some(Arc::new(latest.clone())));
        let mut scopes = latest.scopes.clone();
        let (token_endpoint, resource) = match (&latest.token_endpoint, &self.base_url) {
            (Some(ep), _) => (
                ep.clone(),
                latest
                    .resource
                    .clone()
                    .unwrap_or_else(|| self.server_url.clone()),
            ),
            (None, Some(base_url)) => {
                let metadata = self.current_metadata(base_url, &latest).await?;
                metadata.add_offline_access(&mut scopes);
                let resource = latest
                    .resource
                    .clone()
                    .unwrap_or_else(|| base_url.to_string());
                (metadata.token_endpoint, resource)
            }
            (None, None) => {
                return Err(format!(
                    "OAuth credentials for `{}` do not name their token endpoint",
                    self.server_name
                ));
            }
        };
        let request = nanocode_mcp::oauth::refresh_token_request(
            &latest.client_authentication(),
            refresh_token,
            &scopes,
            &resource,
        );
        let response = match timeout(
            REFRESH_REQUEST_TIMEOUT,
            super::token_endpoint_request(&self.http, &token_endpoint, request),
        )
        .await
        {
            Ok(Ok(response)) => response,
            Ok(Err(error @ TokenError::Rejected(_))) => {
                self.require_auth().await;
                return Err(format!(
                    "OAuth refresh token for `{}` was rejected; authorization required: OAuth refresh token was rejected: {error}",
                    self.server_name
                ));
            }
            Ok(Err(_)) | Err(_) if rejected_access_token.is_none() && !latest.expired() => {
                self.credentials.store(Some(Arc::new(latest)));
                return Ok(());
            }
            Ok(Err(error)) => {
                return Err(format!(
                    "temporarily failed to refresh OAuth credentials for `{}`: OAuth token refresh failed: {error}",
                    self.server_name
                ));
            }
            Err(_) => {
                return Err(format!(
                    "timed out after {REFRESH_REQUEST_TIMEOUT:?} refreshing OAuth credentials for `{}`",
                    self.server_name
                ));
            }
        };
        let refreshed = McpOAuthCredentials::from_refresh_response(
            latest.client_id.clone(),
            &response,
            &latest,
        );
        self.store
            .save(&self.server_name, &self.server_url, &refreshed)
            .await
            .map_err(|e| {
                format!(
                    "failed to persist refreshed OAuth credentials for `{}`: {e}",
                    self.server_name
                )
            })?;
        self.settled
            .store(Some(Arc::new(refreshed.access_token.clone())));
        self.credentials.store(Some(Arc::new(refreshed)));
        Ok(())
    }

    async fn current_metadata(
        &self,
        base_url: &nanocode_http::Url,
        latest: &McpOAuthCredentials,
    ) -> Result<nanocode_mcp::oauth::AuthorizationMetadata, String> {
        let name = &self.server_name;
        let metadata = timeout(
            REFRESH_REQUEST_TIMEOUT,
            super::discover(&self.http, base_url, &super::DiscoveryPolicy::default()),
        )
        .await
        .map_err(|_| {
            format!(
                "timed out after {REFRESH_REQUEST_TIMEOUT:?} resolving current OAuth metadata for `{name}`"
            )
        })?
        .map_err(|e| format!("failed to resolve current OAuth metadata for `{name}`: {e}"))?
        .metadata;
        super::validate_authorization_server_endpoints(&metadata, false)
            .map_err(|e| format!("current OAuth metadata for `{name}` is invalid: {e}"))?;
        let current_issuer = super::authorization_issuer(&metadata)?;
        super::validate_refresh_token_issuer(latest, current_issuer.as_deref())
            .map_err(|e| format!("OAuth refresh credentials for `{name}` cannot be used: {e}"))?;
        Ok(metadata)
    }
}
