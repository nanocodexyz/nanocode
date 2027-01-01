use crate::http::{Auth, Client, ClientError, Endpoint, Failure, RetryPolicy, Route};
use crate::oauth::{jstr, ju64, locate_path, present};
use nanocode_google_auth::GoogleAuth;
use nanocode_http::Method;
use nanocode_http::layer::Sender;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub const VERTEX_SERVICE: &str = "aiplatform.googleapis.com";
pub const STATE_FILE: &str = "antigravity.json";
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
const ENABLE_DEADLINE: Duration = Duration::from_secs(300);
const PROBE_BODY: &str = r#"{"contents":[{"role":"user","parts":[{"text":"ping"}]}]}"#;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Project {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Probe {
    Ready,
    Disabled,
    NoBilling,
    Denied,
    ModelMissing,
    Reauth,
    Failed(String),
}

impl Probe {
    pub const fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }
    pub const fn rules_out(&self) -> bool {
        matches!(self, Self::Disabled | Self::NoBilling | Self::Denied)
    }

    pub fn describe(&self) -> String {
        match self {
            Self::Ready => "Vertex AI answers".into(),
            Self::Disabled => format!("{VERTEX_SERVICE} is not enabled"),
            Self::NoBilling => "no billing account".into(),
            Self::Denied => "no permission to call Vertex AI".into(),
            Self::ModelMissing => "the model is not served in this location".into(),
            Self::Reauth => "the Google sign-in needs to be renewed".into(),
            Self::Failed(d) => format!("probe failed: {d}"),
        }
    }

    pub fn from_error(error: &ClientError) -> Self {
        match error.failure() {
            Failure::ServiceDisabled => Self::Disabled,
            Failure::BillingDisabled => Self::NoBilling,
            Failure::PermissionDenied => Self::Denied,
            Failure::ModelNotFound => Self::ModelMissing,
            Failure::Reauth => Self::Reauth,
            _ => Self::Failed(error.to_string().lines().next().unwrap_or_default().into()),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Discovery {
    pub chosen: Option<Project>,
    pub probed: Vec<(Project, Probe)>,
}

#[derive(Clone)]
pub struct Projects {
    auth: GoogleAuth,
    sender: Arc<dyn Sender>,
    vertex_base: Option<String>,
    resource_manager: String,
    service_usage: String,
}

fn base(lookup: &dyn Fn(&str) -> Option<String>, name: &str, default: &str) -> String {
    present(lookup(name))
        .unwrap_or_else(|| default.to_owned())
        .trim_end_matches('/')
        .trim_end_matches("/v1")
        .to_owned()
}

impl Projects {
    pub fn new(
        auth: GoogleAuth,
        sender: Arc<dyn Sender>,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let rm = "CLOUDSDK_API_ENDPOINT_OVERRIDES_CLOUDRESOURCEMANAGER";
        let su = "CLOUDSDK_API_ENDPOINT_OVERRIDES_SERVICEUSAGE";
        Self {
            vertex_base: present(lookup("GOOGLE_VERTEX_BASE_URL")),
            resource_manager: base(lookup, rm, "https://cloudresourcemanager.googleapis.com"),
            service_usage: base(lookup, su, "https://serviceusage.googleapis.com"),
            auth,
            sender,
        }
    }

    pub const fn auth(&self) -> &GoogleAuth {
        &self.auth
    }

    pub fn endpoint(&self, project: &str, location: &str) -> Endpoint {
        Endpoint::for_vertex(&self.auth, self.vertex_base.as_deref(), project, location)
    }

    fn api(&self, base: &str, auth: GoogleAuth) -> Client {
        let mut ep = self.endpoint("", crate::http::VERTEX_GLOBAL_LOCATION);
        base.clone_into(&mut ep.base_url);
        ep.auth = Auth::Google(auth);
        ep.route = Route::VertexExpress;
        Client::new(ep, Arc::clone(&self.sender)).with_retry(RetryPolicy::NONE)
    }

    pub async fn list(&self) -> Result<Vec<Project>, ClientError> {
        let client = self.api(&self.resource_manager, self.auth.clone());
        let (mut projects, mut token) = (Vec::new(), String::new());
        for _ in 0..20 {
            let mut path = "/v1/projects?filter=lifecycleState%3AACTIVE&pageSize=500".to_owned();
            if !token.is_empty() {
                path.push_str("&pageToken=");
                path.push_str(&token);
            }
            let page = client.json(Method::GET, &path, "").await?;
            for p in page
                .get("projects")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if jstr(p, "lifecycleState").is_none_or(|s| s == "ACTIVE")
                    && let Some(id) = jstr(p, "projectId")
                {
                    let name = jstr(p, "name").unwrap_or(id).to_owned();
                    projects.push(Project {
                        id: id.to_owned(),
                        name,
                    });
                }
            }
            match jstr(&page, "nextPageToken") {
                Some(next) if !next.is_empty() => next.clone_into(&mut token),
                _ => break,
            }
        }
        Ok(projects)
    }

    pub async fn call(
        &self,
        project: &str,
        location: &str,
        model: &str,
    ) -> Result<(), ClientError> {
        let ep = self.endpoint(project, location);
        let client = Client::new(ep, Arc::clone(&self.sender)).with_retry(RetryPolicy::NONE);
        let path = client.endpoint().model_path(model, "countTokens");
        let call = client.json(Method::POST, &path, PROBE_BODY);
        nanocode_platform::timeout(PROBE_TIMEOUT, call)
            .await
            .map_err(|_| ClientError::Transport(format!("no answer within {PROBE_TIMEOUT:?}")))?
            .map(drop)
    }

    pub async fn probe(&self, project: &str, location: &str, model: &str) -> Probe {
        let mut last = Probe::Failed("not probed".into());
        for attempt in 0..3 {
            if attempt > 0 {
                nanocode_platform::sleep(Duration::from_secs(2)).await;
            }
            last = match self.call(project, location, model).await {
                Ok(()) => return Probe::Ready,
                Err(e) => Probe::from_error(&e),
            };
            if last != Probe::Disabled {
                return last;
            }
        }
        last
    }

    pub async fn probe_all(&self, projects: &[Project], loc: &str, model: &str) -> Vec<Probe> {
        nanocode_sync::join_in_order(projects.iter().map(|p| self.probe(&p.id, loc, model))).await
    }

    pub async fn discover(
        &self,
        loc: &str,
        model: &str,
        skip: Option<&str>,
    ) -> Result<Discovery, ClientError> {
        let mut projects = self.list().await?;
        projects.retain(|p| Some(p.id.as_str()) != skip);
        projects.truncate(64);
        let probes = self.probe_all(&projects, loc, model).await;
        let probed: Vec<_> = projects.into_iter().zip(probes).collect();
        let chosen = probed
            .iter()
            .find(|(_, p)| p.is_ready())
            .map(|(p, _)| p.clone());
        Ok(Discovery { chosen, probed })
    }

    pub async fn enable(&self, project: &str) -> Result<(), ClientError> {
        let auth = self.auth.clone().with_user_project(project.to_owned());
        let client = self.api(&self.service_usage, auth);
        let url = format!("/v1/projects/{project}/services/{VERTEX_SERVICE}:enable");
        let mut op = client.json(Method::POST, &url, "{}").await?;
        let started = nanocode_platform::now();
        loop {
            if op.get("done").and_then(Value::as_bool) == Some(true) {
                let Some(err) = op.get("error") else {
                    return Ok(());
                };
                let status = ju64(err, "code")
                    .and_then(|c| u16::try_from(c).ok())
                    .unwrap_or(0);
                let body = serde_json::json!({ "error": err }).to_string();
                return Err(ClientError::Status {
                    status,
                    body,
                    hint: None,
                });
            }
            let Some(name) = jstr(&op, "name") else {
                return Ok(());
            };
            if started.elapsed() > ENABLE_DEADLINE {
                let msg = format!(
                    "enabling {VERTEX_SERVICE} in {project} did not finish within {ENABLE_DEADLINE:?} (operation {name})"
                );
                return Err(ClientError::Transport(msg));
            }
            let path = format!("/v1/{name}");
            nanocode_platform::sleep(Duration::from_secs(3)).await;
            op = client.json(Method::GET, &path, "").await?;
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saved {
    pub project: String,
    pub location: String,
    pub model: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct StateFile {
    #[serde(default)]
    vertex: BTreeMap<String, Saved>,
}

#[derive(Clone, Debug, Default)]
pub struct Store {
    path: Option<PathBuf>,
}

impl Store {
    pub const fn new(path: Option<PathBuf>) -> Self {
        Self { path }
    }

    pub fn locate(configured: Option<PathBuf>, lookup: &dyn Fn(&str) -> Option<String>) -> Self {
        Self {
            path: locate_path(configured, lookup, STATE_FILE).ok(),
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    async fn read(&self) -> StateFile {
        let Some(path) = self.path.clone() else {
            return StateFile::default();
        };
        read_bytes(path)
            .await
            .ok()
            .and_then(|r| serde_json::from_slice(&r).ok())
            .unwrap_or_default()
    }

    pub async fn load(&self, identity: &str) -> Option<Saved> {
        self.read()
            .await
            .vertex
            .remove(identity)
            .filter(|s| !s.project.is_empty())
    }

    pub async fn save(&self, identity: &str, saved: Saved) -> Result<String, String> {
        let path = self
            .path
            .clone()
            .ok_or("nanocode has no home directory to save it in")?;
        let mut state = self.read().await;
        state.vertex.insert(identity.to_owned(), saved);
        let raw = serde_json::to_vec_pretty(&state).map_err(|e| e.to_string())?;
        write_bytes(path.clone(), raw).await?;
        Ok(path.display().to_string())
    }
}

#[cfg(not(target_family = "wasm"))]
async fn read_bytes(path: PathBuf) -> Result<Vec<u8>, String> {
    nanocode_platform::spawn_blocking(move || std::fs::read(path))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[cfg(target_family = "wasm")]
async fn read_bytes(_: PathBuf) -> Result<Vec<u8>, String> {
    Err("files are not readable in WASM".into())
}

#[cfg(not(target_family = "wasm"))]
async fn write_bytes(path: PathBuf, raw: Vec<u8>) -> Result<(), String> {
    nanocode_platform::spawn_blocking(move || {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p)?;
        }
        let staged = path.with_extension("json.tmp");
        std::fs::write(&staged, raw)?;
        std::fs::rename(&staged, &path)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[cfg(target_family = "wasm")]
async fn write_bytes(_: PathBuf, _: Vec<u8>) -> Result<(), String> {
    Err("files are not writable in WASM".into())
}
