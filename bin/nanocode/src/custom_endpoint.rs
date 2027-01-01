pub(crate) mod resolve;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use nanocode::{
    HarnessFamily, Model, ModelSelection,
    claude::ClaudeClient,
    codex::{
        OpenAiAuth,
        transport::{
            ApiFormat, ChatGateway, ResponsesTransport, install_default_rustls_crypto_provider,
            models_endpoint,
        },
    },
};
use nanocode_http::types::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use nanocode_sync::SetOnce;

use crate::{cli::GatewayArgs, host::ModelClients};
use resolve::{
    ANTHROPIC_BASE_URLS, ANTHROPIC_CREDENTIALS, API_FORMAT, AnthropicEndpoint, AnthropicScheme,
    Credential, Flags, OPENAI_BASE_URLS, OPENAI_CREDENTIALS, OpenAi, OpenAiEndpoint,
    SAVED_OPENAI_API_KEY, SAVED_OPENAI_BASE_URL, SessionEndpoint,
};

const MODELS_URL: &str = "NANOCODE_MODELS_URL";
const SAVED_ANTHROPIC_API_KEY: &str = "anthropic-api-key";
const LIST_TIMEOUT: Duration = Duration::from_secs(15);

pub(crate) fn env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

pub(crate) fn saved_path(name: &str) -> Result<PathBuf, String> {
    Ok(nanocode_home::AgentHome::from_env()
        .map_err(|e| e.to_string())?
        .nanocode_home()
        .join(name))
}

pub(crate) fn save_env_key(path: &Path, name: &str, key: &str) {
    if let Err(e) = remember(path, key) {
        eprintln!("nanocode: could not save {name} to {}: {e}", path.display());
    }
}

pub(crate) fn sensitive_header(value: &str, source: &str) -> Result<HeaderValue, String> {
    let mut header = HeaderValue::from_str(value).map_err(|e| format!("{source}: {e}"))?;
    header.set_sensitive(true);
    Ok(header)
}

pub(crate) fn bearer_header(secret: &str, source: &str) -> Result<HeaderValue, String> {
    sensitive_header(&format!("Bearer {secret}"), source)
}

pub(crate) fn spawn_listing<T: Send + Sync + 'static>(
    thread: &str,
    label: &str,
    fetch: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<Arc<SetOnce<Result<T, String>>>, String> {
    install_default_rustls_crypto_provider();
    let listing = Arc::new(SetOnce::new());
    let filled = Arc::clone(&listing);
    std::thread::Builder::new()
        .name(thread.to_owned())
        .spawn(move || drop(filled.set(fetch())))
        .map_err(|e| format!("failed to start listing {label}: {e}"))?;
    Ok(listing)
}

pub(crate) async fn wait_listing<T>(listing: &SetOnce<Result<T, String>>) -> Result<(), String> {
    listing
        .wait()
        .await
        .as_ref()
        .map(drop)
        .map_err(Clone::clone)
}

pub(crate) fn listed_offers<'a, T>(
    listing: &'a SetOnce<Result<Vec<T>, String>>,
    label: &str,
    url: &str,
) -> Result<&'a [T], String> {
    match listing.get() {
        None => Err(format!("listing {label} from {url}…")),
        Some(Err(e)) => Err(e.clone()),
        Some(Ok(offers)) => Ok(offers),
    }
}

pub(crate) fn codex_selection(id: &str) -> ModelSelection {
    match Model::known(id).filter(|m| Model::ALL.contains(m) && m.as_str() == id) {
        Some(m) => ModelSelection::Codex(m),
        None => ModelSelection::Codex(Model::Custom(nanocode::CustomModel::new(id))),
    }
}

pub(crate) fn fetch_json<T: serde::de::DeserializeOwned>(
    url: &str,
    label: &str,
    no_redirect: bool,
    key: Option<&Credential>,
) -> Result<T, String> {
    let runtime = nanocode_executor::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    runtime.block_on(async {
        let client = if no_redirect {
            no_redirect_http_client()?
        } else {
            nanocode_http::client().clone()
        };
        let mut req = client.get(url).timeout(LIST_TIMEOUT);
        if let Some(key) = key {
            req = req.bearer_auth(&key.secret);
        }
        let resp = req
            .send()
            .await
            .map(nanocode_http::decode_flate_response)
            .map_err(|e| {
                format!(
                    "failed to list {label} from {url}: {}",
                    nanocode_http::error_detail(&e)
                )
            })?;
        let status = resp.status();
        if no_redirect
            && matches!(
                status,
                nanocode_http::StatusCode::UNAUTHORIZED | nanocode_http::StatusCode::FORBIDDEN
            )
        {
            return Err(match key {
                Some(key) => format!(
                    "{url} refused the key in {} (HTTP {status}); set a valid key or another base URL",
                    key.source
                ),
                None => format!(
                    "{url} needs a key (HTTP {status}); set NANOCODE_OPENAI_API_KEY or OPENAI_API_KEY"
                ),
            });
        }
        if !status.is_success() {
            return Err(format!("failed to list {label} from {url}: HTTP {status}"));
        }
        let kind = if no_redirect { "an OpenAI model list" } else { "a model list" };
        resp.json()
            .await
            .map_err(|e| format!("{url} did not return {kind}: {e}"))
    })
}

fn flags(args: &GatewayArgs) -> Flags<'_> {
    Flags {
        base_url: args.base_url.as_deref(),
        api_format: args.api_format,
        gateway: args.gateway.is_some() || args.gateway_base_url.is_some(),
    }
}

pub(crate) fn may_list_models(clients: &ModelClients, args: &GatewayArgs) -> bool {
    if args.base_url.is_some() {
        return resolve::requested_format(&flags(args), &env) != Ok(Some(ApiFormat::Anthropic));
    }
    env(MODELS_URL).is_some()
        || (!clients.supplies_openai()
            && (args.api_format.is_some()
                || OPENAI_BASE_URLS.into_iter().any(|n| env(n).is_some())
                || nanocode_home::AgentHome::from_env().is_ok_and(|h| {
                    !matches!(
                        h.nanocode_home().join(SAVED_OPENAI_BASE_URL).try_exists(),
                        Ok(false)
                    )
                })))
}

pub(crate) fn subscriptions(
    clients: ModelClients,
    args: &GatewayArgs,
    home: &Path,
) -> Result<ModelClients, String> {
    if !home.is_absolute() || !home.is_dir() {
        return Err("--auth-home must be an existing absolute directory".to_owned());
    }
    if args.base_url.is_some() || args.api_format.is_some() {
        return Err("--auth-home cannot be combined with --base-url or --api-format".to_owned());
    }
    if args.gateway.is_some() || clients.supplies_openai() || clients.supplies_claude() {
        return Err("--auth-home cannot be combined with a gateway or supplied client".to_owned());
    }
    if let Some(name) = [API_FORMAT, MODELS_URL, "CODEX_AUTHAPI_BASE_URL"]
        .into_iter()
        .chain(OPENAI_BASE_URLS)
        .chain(ANTHROPIC_BASE_URLS)
        .chain(OPENAI_CREDENTIALS)
        .chain(ANTHROPIC_CREDENTIALS.map(|(n, _)| n))
        .find(|n| env(n).is_some())
        .or_else(|| crate::vertex_claude::enabled().then_some(crate::vertex_claude::USE_VERTEX))
    {
        return Err(format!(
            "unset {name} to use --auth-home for subscription logins"
        ));
    }
    let dir = home
        .canonicalize()
        .map_err(|e| format!("--auth-home: {e}"))?;
    Ok(clients.subscriptions(dir))
}

pub fn apply(clients: ModelClients, args: &GatewayArgs) -> Result<ModelClients, String> {
    let flags = flags(args);
    match resolve::session(&flags, &env)? {
        Some(SessionEndpoint::OpenAi(ep)) if !clients.supplies_openai() => {
            custom_openai(clients.for_session_endpoint(), ep, false)
        }
        Some(SessionEndpoint::Anthropic(ep)) if !clients.supplies_claude() => {
            custom_anthropic(clients.for_session_endpoint(), ep)
        }
        Some(_) => {
            Err("this binary supplies its own model client; --base-url is unavailable".to_owned())
        }
        None => {
            let clients = openai(anthropic(clients)?, &flags)?;
            crate::opencode_go::apply(clients).and_then(crate::openrouter::apply)
        }
    }
}

fn openai(clients: ModelClients, flags: &Flags<'_>) -> Result<ModelClients, String> {
    let route = if clients.supplies_openai() {
        OpenAi::Unset(OPENAI_CREDENTIALS.into_iter().find_map(|name| {
            env(name).map(|secret| Credential {
                source: name.to_owned(),
                secret,
            })
        }))
    } else {
        resolve::openai(flags, &env, &|name| {
            let path = saved_path(name)?;
            Ok(saved(&path)?.map(|secret| Credential {
                source: path.display().to_string(),
                secret,
            }))
        })?
    };
    match route {
        OpenAi::Unset(key) => match env(MODELS_URL) {
            Some(url) => listing(clients, url, key),
            None => Ok(clients),
        },
        OpenAi::Official { key, remember } => official_openai(clients, key, remember),
        OpenAi::Custom(ep) => custom_openai(clients, ep, true),
    }
}

fn official_openai(
    clients: ModelClients,
    key: Credential,
    remembers: bool,
) -> Result<ModelClients, String> {
    if remembers {
        sensitive_header(&key.secret, &key.source)?;
        let path = saved_path(SAVED_OPENAI_API_KEY)?;
        let base_path = saved_path(SAVED_OPENAI_BASE_URL)?;
        if let Err(e) = remember(&path, &key.secret).and_then(|()| forget(&base_path)) {
            eprintln!(
                "nanocode: could not save {} to {}: {e}",
                key.source,
                path.display()
            );
        }
    }
    install_default_rustls_crypto_provider();
    let clients = match env(MODELS_URL) {
        Some(url) => listing(clients, url, Some(key.clone()))?,
        None => clients,
    };
    if signed_in_to_chatgpt(&key.source)? {
        return Ok(clients);
    }
    let auth = OpenAiAuth::api_key(key.secret);
    Ok(clients.openai(move || nanocode::OpenAi::builder(auth.clone())))
}

fn custom_openai(
    clients: ModelClients,
    endpoint: OpenAiEndpoint,
    may_use_chatgpt: bool,
) -> Result<ModelClients, String> {
    if let Some(key) = &endpoint.key {
        sensitive_header(&key.secret, &key.source)?;
    }
    install_default_rustls_crypto_provider();
    let models_url = match env(MODELS_URL) {
        Some(url) => url,
        None => models_endpoint(&endpoint.url).map_err(|e| e.to_string())?,
    };
    let native = may_use_chatgpt
        && signed_in_to_chatgpt(
            endpoint
                .key
                .as_ref()
                .map_or("the configured endpoint", |k| k.source.as_str()),
        )?;
    let mut clients = listing(clients, models_url, endpoint.key.clone())?
        .unlisted_models(HarnessFamily::Codex)
        .custom_openai(endpoint.clone());
    if native {
        clients = clients.native_openai(|| nanocode::OpenAi::builder(OpenAiAuth::chatgpt()));
    }
    let auth = match endpoint.key {
        Some(key) => OpenAiAuth::api_key(key.secret),
        None => OpenAiAuth::gateway_managed(),
    };
    if endpoint.format == ApiFormat::OpenAiChat {
        let url = endpoint.url;
        return Ok(clients.openai(move || {
            nanocode::OpenAi::builder(auth.clone())
                .chat_gateway(ChatGateway::custom(url.clone()))
                .custom_model_function_tools()
        }));
    }
    let base = endpoint
        .format
        .api_base_url(&endpoint.url)
        .map_err(|e| e.to_string())?;
    let http = no_redirect_http_client()?;
    Ok(clients.openai(move || {
        nanocode::OpenAi::builder(auth.clone())
            .api_base_url(base.clone())
            .custom_model_function_tools()
            .http_client(http.clone())
            .transport(ResponsesTransport::Https)
    }))
}

pub(crate) fn no_redirect_http_client() -> Result<nanocode_http::Client, String> {
    install_default_rustls_crypto_provider();
    nanocode_http::Client::builder()
        .redirect(nanocode_http::redirect::Policy::none())
        .default_headers(nanocode_http::accept_encoding(HeaderMap::new()))
        .build()
        .map_err(|e| e.to_string())
}

fn forget(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn listing(
    clients: ModelClients,
    url: String,
    key: Option<Credential>,
) -> Result<ModelClients, String> {
    let listed_url = url.clone();
    let listing = spawn_listing(
        "nanocode-models",
        &format!("models from {url}"),
        move || list(&listed_url, key.as_ref()),
    )?;
    Ok(clients.listing(url, listing))
}

pub(crate) fn claude_openai(
    clients: &ModelClients,
) -> Result<Option<(String, Option<String>)>, String> {
    let route = match clients.custom_openai_endpoint() {
        Some(ep) => OpenAi::Custom(ep.clone()),
        None if clients.has_session_endpoint() => OpenAi::Unset(None),
        None => resolve::openai(&Flags::default(), &env, &|_| Ok(None))?,
    };
    Ok(match route {
        OpenAi::Unset(_) => None,
        OpenAi::Custom(ep) if ep.format == ApiFormat::OpenAiChat => None,
        OpenAi::Custom(ep) => Some((ep.url, ep.key.map(|k| k.secret))),
        OpenAi::Official { key, .. } => {
            let official = nanocode::codex::OpenAiAuthMode::ApiKey.default_api_base_url();
            let url = ApiFormat::OpenAiResponses
                .endpoint(official)
                .map_err(|e| e.to_string())?;
            Some((url, Some(key.secret)))
        }
    })
}

fn effective_anthropic(clients: &ModelClients) -> Result<Option<AnthropicEndpoint>, String> {
    match clients.custom_claude_endpoint() {
        Some(ep) => Ok(Some(ep.clone())),
        None if clients.has_session_endpoint() => Ok(None),
        None => resolve::anthropic(&env),
    }
}

pub(crate) fn anthropic_bearer_source(clients: &ModelClients) -> Option<String> {
    effective_anthropic(clients)
        .ok()
        .flatten()
        .and_then(|ep| ep.credential)
        .filter(|(scheme, _)| *scheme == AnthropicScheme::Bearer)
        .map(|(_, key)| key.source)
}

pub(crate) fn codex_anthropic(
    clients: &ModelClients,
) -> Result<Option<(String, Option<String>)>, String> {
    Ok(match effective_anthropic(clients)? {
        Some(ep) => match ep.credential {
            Some((AnthropicScheme::Bearer, _)) => None,
            Some((AnthropicScheme::ApiKey, key)) => Some((ep.url, Some(key.secret))),
            None => Some((ep.url, None)),
        },
        None => anthropic_api_key().map(|key| {
            (
                nanocode::claude::ANTHROPIC_MESSAGES_URL.to_owned(),
                Some(key.secret),
            )
        }),
    })
}

fn anthropic_api_key() -> Option<Credential> {
    ANTHROPIC_CREDENTIALS
        .iter()
        .filter(|(_, scheme)| *scheme == AnthropicScheme::ApiKey)
        .find_map(|(name, _)| {
            env(name).map(|secret| Credential {
                source: (*name).to_owned(),
                secret,
            })
        })
}

fn signed_in_to_chatgpt(key: &str) -> Result<bool, String> {
    let path = nanocode::codex::auth::chatgpt_auth_file().map_err(|e| e.to_string())?;
    if !path
        .try_exists()
        .map_err(|e| format!("{}: {e}", path.display()))?
    {
        return Ok(false);
    }
    let ready = nanocode::codex::auth::load_chatgpt_auth(&path)
        .map_err(|e| e.to_string())
        .and_then(|auth| auth.validate().map_err(|e| e.to_string()));
    match ready {
        Ok(()) => Ok(true),
        Err(e) => {
            eprintln!(
                "nanocode: the ChatGPT sign-in in {} is unusable ({e}); using {key}",
                path.display()
            );
            Ok(false)
        }
    }
}

fn anthropic(clients: ModelClients) -> Result<ModelClients, String> {
    if clients.supplies_claude() {
        return Ok(clients);
    }
    if crate::vertex_claude::enabled() {
        let vertex = crate::vertex_claude::VertexClaude::from_env()?;
        let url = vertex.messages_url();
        let http = ClaudeClient::http_client();
        return Ok(clients
            .unlisted_models(HarnessFamily::Claude)
            .claude(move || {
                ClaudeClient::with_auth_headers(http.clone(), url.clone(), HeaderMap::new())
                    .with_http_layer(vertex.clone())
            }));
    }
    match resolve::anthropic(&env)? {
        Some(ep) => custom_anthropic(clients, ep),
        None => behind_login(clients),
    }
}

fn custom_anthropic(
    clients: ModelClients,
    endpoint: AnthropicEndpoint,
) -> Result<ModelClients, String> {
    let mut headers = HeaderMap::new();
    if let Some((scheme, cred)) = &endpoint.credential {
        let (name, value) = match scheme {
            AnthropicScheme::ApiKey => (
                HeaderName::from_static("x-api-key"),
                sensitive_header(&cred.secret, &cred.source)?,
            ),
            AnthropicScheme::Bearer => (AUTHORIZATION, bearer_header(&cred.secret, &cred.source)?),
        };
        headers.insert(name, value);
    }
    install_default_rustls_crypto_provider();
    let http = ClaudeClient::custom_endpoint_http_client();
    let url = endpoint.url.clone();
    Ok(clients
        .unlisted_models(HarnessFamily::Claude)
        .with_custom_claude_endpoint(endpoint)
        .claude(move || {
            ClaudeClient::with_auth_headers(http.clone(), url.clone(), headers.clone())
                .with_custom_endpoint()
        }))
}

fn behind_login(clients: ModelClients) -> Result<ModelClients, String> {
    let path = saved_path(SAVED_ANTHROPIC_API_KEY)?;
    let (name, key) = match anthropic_api_key() {
        Some(cred) => {
            sensitive_header(&cred.secret, &cred.source)?;
            save_env_key(&path, &cred.source, &cred.secret);
            (cred.source, cred.secret)
        }
        None => match saved(&path)? {
            Some(key) => (path.display().to_string(), key),
            None => return Ok(clients),
        },
    };
    sensitive_header(&key, &name)?;
    Ok(clients.claude(move || {
        ClaudeClient::subscription_or_key(&key)
            .expect("the Anthropic API key was checked when the clients were built")
    }))
}

pub(crate) fn saved(path: &Path) -> Result<Option<String>, String> {
    use std::io::Read as _;
    if !path
        .try_exists()
        .map_err(|e| format!("{}: {e}", path.display()))?
    {
        return Ok(None);
    }
    let mut key = String::new();
    #[cfg(unix)]
    let mut file = nanocode_home::private::open(path).map_err(|e| e.to_string())?;
    #[cfg(not(unix))]
    let mut file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    file.read_to_string(&mut key)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let key = key.trim();
    if key.is_empty() {
        return Err(format!("{} is empty; delete it", path.display()));
    }
    Ok(Some(key.to_owned()))
}

pub(crate) fn remember(path: &Path, key: &str) -> Result<(), String> {
    if saved(path).ok().flatten().as_deref() == Some(key) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    #[cfg(unix)]
    return nanocode_home::private::replace(path, key.as_bytes()).map_err(|e| e.to_string());
    #[cfg(not(unix))]
    std::fs::write(path, key).map_err(|e| format!("{}: {e}", path.display()))
}

fn list(url: &str, key: Option<&Credential>) -> Result<crate::host::Listed, String> {
    #[derive(serde::Deserialize)]
    struct List {
        data: Vec<Entry>,
    }
    #[derive(serde::Deserialize)]
    struct Entry {
        id: String,
        context_window: Option<u64>,
    }
    let list: List = fetch_json(url, "models", true, key)?;
    let mut ids = Vec::new();
    for entry in list.data {
        let id = entry.id.trim();
        if !id.is_empty() && !ids.iter().any(|(known, _): &(String, _)| known == id) {
            ids.push((id.to_owned(), entry.context_window));
        }
    }
    if ids.is_empty() {
        return Err(format!("{url} listed no models"));
    }
    Ok(crate::host::Listed {
        models: ids
            .iter()
            .map(|(id, _)| Model::Custom(nanocode::CustomModel::new(id)))
            .collect(),
        windows: ids
            .iter()
            .filter_map(|(id, window)| {
                match (id.parse::<Model>(), id.parse::<nanocode::ClaudeModel>()) {
                    (Ok(model), Err(_)) if model.is_custom() => window.map(|t| (model, t)),
                    _ => None,
                }
            })
            .collect(),
    })
}
