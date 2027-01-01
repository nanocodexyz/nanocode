use std::sync::Arc;

use nanocode::antigravity::{Client, GoogleAuth, vertex_base_url};
use nanocode_http::{
    Method,
    layer::{BoxFuture, Error, Layer, Next, Request, Response, Sender},
    types::header::{AUTHORIZATION, HeaderName, HeaderValue},
};
use nanocode_sync::{Atom, SingleFlight};

use crate::custom_endpoint::{bearer_header, env};

pub const USE_VERTEX: &str = "CLAUDE_CODE_USE_VERTEX";
pub const ANTHROPIC_VERSION: &str = "vertex-2023-10-16";
const PROJECT_VARIABLES: [&str; 2] = ["ANTHROPIC_VERTEX_PROJECT_ID", "GOOGLE_CLOUD_PROJECT"];
const REGION_VARIABLES: [&str; 2] = ["CLOUD_ML_REGION", "GOOGLE_CLOUD_LOCATION"];
const BASE_URL: &str = "ANTHROPIC_VERTEX_BASE_URL";
const DEFAULT_REGION: &str = "global";
const USER_PROJECT: &str = "x-goog-user-project";

pub fn enabled() -> bool {
    env(USE_VERTEX).is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

#[derive(Clone)]
struct Resolved {
    auth: GoogleAuth,
    project: String,
}

struct Shared {
    sender: Arc<dyn Sender>,
    base: String,
    region: String,
    resolved: Atom<Option<Resolved>>,
    flight: SingleFlight<Result<Resolved, String>>,
}

#[derive(Clone)]
pub struct VertexClaude {
    shared: Arc<Shared>,
}

impl VertexClaude {
    pub fn from_env() -> Result<Self, String> {
        let region = REGION_VARIABLES
            .iter()
            .find_map(|n| env(n))
            .unwrap_or_else(|| DEFAULT_REGION.to_owned());
        let base = env(BASE_URL)
            .unwrap_or_else(|| vertex_base_url(&region))
            .trim_end_matches('/')
            .to_owned();
        let sender = Client::native_sender().map_err(|e| format!("{USE_VERTEX}: {e}"))?;
        Ok(Self {
            shared: Arc::new(Shared {
                sender,
                base,
                region,
                resolved: Atom::new(None),
                flight: SingleFlight::default(),
            }),
        })
    }

    pub fn messages_url(&self) -> String {
        format!("{}/v1/messages", self.shared.base)
    }

    async fn resolve(&self) -> Result<Resolved, String> {
        if let Some(resolved) = self.shared.resolved.read(Clone::clone) {
            return Ok(resolved);
        }
        let shared = Arc::clone(&self.shared);
        self.shared
            .flight
            .run(move || async move {
                let lookup = |name: &str| std::env::var(name).ok();
                let auth = GoogleAuth::discover(&lookup, Arc::clone(&shared.sender))
                    .await
                    .map_err(|e| format!("Claude on Vertex AI ({USE_VERTEX}): {e}"))?;
                let configured = PROJECT_VARIABLES.iter().find_map(|n| env(n));
                let project = auth.resolve_project(configured.as_deref(), &lookup).ok_or_else(|| {
                    format!(
                        "Claude on Vertex AI needs a Google Cloud project: set ANTHROPIC_VERTEX_PROJECT_ID or GOOGLE_CLOUD_PROJECT (the {} credentials from {} name none)",
                        auth.kind().name(),
                        auth.origin()
                    )
                })?;
                let resolved = Resolved {
                    auth: auth.with_user_project(project.clone()),
                    project,
                };
                shared.resolved.set(Some(resolved.clone()));
                Ok(resolved)
            })
            .await
    }

    async fn rewrite(&self, req: &mut Request, project: &str) -> Result<(), Error> {
        if req.method != Method::POST || !req.url.ends_with("/messages") {
            return Ok(());
        }
        let sent = req.body.collect().await?;
        let mut body: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(&sent)
            .map_err(|e| {
                Error::new(format!(
                    "Claude on Vertex AI: the Messages request is not a JSON object: {e}"
                ))
            })?;
        let model = body
            .remove("model")
            .and_then(|m| m.as_str().map(str::to_owned))
            .ok_or_else(|| {
                Error::new("Claude on Vertex AI: the Messages request names no model")
            })?;
        let stream = body
            .get("stream")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let mut ordered = serde_json::Map::new();
        ordered.insert("anthropic_version".to_owned(), ANTHROPIC_VERSION.into());
        ordered.extend(body);
        req.body = serde_json::to_vec(&ordered)
            .map_err(|e| Error::new(format!("Claude on Vertex AI: {e}")))?
            .into();
        let method = if stream {
            "streamRawPredict"
        } else {
            "rawPredict"
        };
        req.url = format!(
            "{}/v1/projects/{project}/locations/{}/publishers/anthropic/models/{model}:{method}",
            self.shared.base, self.shared.region
        );
        req.headers.remove("x-api-key");
        req.headers.remove("anthropic-version");
        Ok(())
    }

    async fn authorize(resolved: &Resolved, req: &mut Request) -> Result<String, Error> {
        let token = resolved
            .auth
            .token()
            .await
            .map_err(|e| Error::new(format!("Claude on Vertex AI: {e}")))?;
        let value = bearer_header(&token, "Claude on Vertex AI").map_err(Error::new)?;
        req.headers.insert(AUTHORIZATION, value);
        if let Some(project) = resolved.auth.user_project()
            && let Ok(value) = HeaderValue::from_str(project)
        {
            req.headers
                .insert(HeaderName::from_static(USER_PROJECT), value);
        }
        Ok(token)
    }
}

impl Layer for VertexClaude {
    fn send<'a>(
        &'a self,
        mut request: Request,
        next: Next<'a>,
    ) -> BoxFuture<'a, Result<Response, Error>> {
        Box::pin(async move {
            let resolved = self.resolve().await.map_err(Error::new)?;
            self.rewrite(&mut request, &resolved.project).await?;
            let mut retry = Request {
                method: request.method.clone(),
                url: request.url.clone(),
                headers: request.headers.clone(),
                body: request.body.clone(),
            };
            let token = Self::authorize(&resolved, &mut request).await?;
            let response = next.send(request).await?;
            if response.status.as_u16() != 401 {
                return Ok(response);
            }
            resolved.auth.invalidate(&token);
            Self::authorize(&resolved, &mut retry).await?;
            next.send(retry).await
        })
    }
}
