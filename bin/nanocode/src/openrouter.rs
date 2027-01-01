use std::sync::Arc;

use nanocode::{ClaudeModel, HarnessFamily, ModelSelection, claude::ClaudeClient};
use nanocode_http::types::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use nanocode_sync::SetOnce;

use crate::custom_endpoint::{
    bearer_header, env, fetch_json, listed_offers, save_env_key, saved, saved_path, spawn_listing,
    wait_listing,
};

const KEY: &str = "OPENROUTER_API_KEY";
const SAVED_KEY: &str = "openrouter-api-key";
const MODELS_URL: &str = "https://openrouter.ai/api/v1/models";
const MESSAGES_URL: &str = "https://openrouter.ai/api/v1/messages";
const MESSAGES: &str = "/api/v1/messages";
const RESPONSES: &str = "/api/v1/responses";
const ANTHROPIC: &str = "anthropic/";
const OPENAI: &str = "openai/";
const TITLE: &str = "Nanocode";
const URL: &str = "https://nanocode.xyz";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Api {
    Responses,
    Messages,
}

pub(crate) struct Offer {
    id: String,
    name: String,
    api: Api,
    window: Option<u64>,
}

type Listing = Arc<SetOnce<Result<Vec<Offer>, String>>>;

#[derive(Clone)]
pub(crate) struct OpenRouter {
    key: Arc<str>,
    listing: Listing,
}

impl OpenRouter {
    pub(crate) const NAME: &str = "openrouter";
    pub(crate) const PREFIX: &str = "openrouter/";
    pub(crate) const ABOUT: &str = "models OpenRouter serves on your OpenRouter API key";

    pub(crate) fn responses(&self) -> nanocode::codex::OpenAiBuilder {
        nanocode::OpenAi::builder(nanocode::codex::OpenAiAuth::api_key(Arc::clone(&self.key)))
            .responses_gateway(
                nanocode::codex::transport::ResponsesGateway::openrouter()
                    .app_title(TITLE)
                    .app_url(URL),
            )
    }

    pub(crate) fn claude(&self) -> Result<ClaudeClient, String> {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, bearer_header(&self.key, KEY)?);
        headers.insert(
            HeaderName::from_static("x-openrouter-title"),
            HeaderValue::from_static(TITLE),
        );
        headers.insert(
            HeaderName::from_static("http-referer"),
            HeaderValue::from_static(URL),
        );
        Ok(ClaudeClient::with_auth_headers(
            ClaudeClient::http_client(),
            MESSAGES_URL.to_owned(),
            headers,
        ))
    }

    pub(crate) async fn load(&self) -> Result<(), String> {
        wait_listing(&self.listing).await
    }

    fn offers(&self) -> Result<&[Offer], String> {
        listed_offers(&self.listing, "OpenRouter models", MODELS_URL)
    }

    pub(crate) fn window(&self, id: &str) -> Option<u64> {
        self.offers().ok()?.iter().find(|o| o.id == id)?.window
    }

    pub(crate) fn model(&self, id: &str) -> Result<ModelSelection, String> {
        if id.is_empty() {
            return Err(format!(
                "name a model after {}, such as {}z-ai/glm-5.3 ('nanocode models' lists them)",
                Self::PREFIX,
                Self::PREFIX
            ));
        }
        let offers = self.offers()?;
        offers
            .iter()
            .find(|o| o.id == id || Self::selection(o).as_str() == id)
            .map(Self::selection)
            .ok_or_else(|| {
                format!(
                    "OpenRouter serves no agent model {id:?}; 'nanocode models' lists the {} it serves",
                    offers.len()
                )
            })
    }

    fn selection(offer: &Offer) -> ModelSelection {
        match offer.api {
            Api::Messages => offer
                .id
                .strip_prefix(ANTHROPIC)
                .map(|n| n.replace('.', "-"))
                .and_then(|n| n.parse::<ClaudeModel>().ok().filter(|m| m.as_str() == n))
                .map_or_else(
                    || ModelSelection::new(HarnessFamily::Claude, &offer.id),
                    ModelSelection::Claude,
                ),
            Api::Responses => match offer.id.strip_prefix(OPENAI).and_then(|name| {
                nanocode::Model::known(name)
                    .filter(|model| nanocode::Model::ALL.contains(model) && model.as_str() == name)
            }) {
                Some(model) => ModelSelection::Codex(model),
                None => ModelSelection::Codex(nanocode::Model::Custom(nanocode::CustomModel::new(
                    &offer.id,
                ))),
            },
        }
    }

    pub(crate) fn group(&self) -> Result<Vec<(ModelSelection, Option<String>)>, String> {
        Ok(self
            .offers()?
            .iter()
            .map(|o| {
                let api = match o.api {
                    Api::Responses => "responses",
                    Api::Messages => "messages",
                };
                let about = [
                    (o.name != o.id).then(|| o.name.clone()),
                    Some(api.to_owned()),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
                (Self::selection(o), Some(about))
            })
            .collect())
    }
}

pub fn apply(clients: crate::host::ModelClients) -> Result<crate::host::ModelClients, String> {
    let path = saved_path(SAVED_KEY)?;
    let key = match env(KEY) {
        Some(key) => {
            save_env_key(&path, KEY, &key);
            key
        }
        None => match saved(&path)? {
            Some(key) => key,
            None => return Ok(clients),
        },
    };
    bearer_header(&key, KEY)?;
    let listing = spawn_listing("nanocode-openrouter", "OpenRouter models", list)?;
    Ok(clients.openrouter(OpenRouter {
        key: Arc::from(key),
        listing,
    }))
}

fn list() -> Result<Vec<Offer>, String> {
    #[derive(serde::Deserialize)]
    struct List {
        data: Vec<Entry>,
    }
    #[derive(serde::Deserialize)]
    struct Entry {
        id: String,
        name: Option<String>,
        context_length: Option<u64>,
        endpoints: Option<Vec<String>>,
        supported_parameters: Option<Vec<String>>,
    }
    let list: List = fetch_json(MODELS_URL, "OpenRouter models", false, None)?;
    let offers: Vec<Offer> = list
        .data
        .into_iter()
        .filter(|e| {
            e.supported_parameters
                .iter()
                .flatten()
                .any(|n| n == "tools")
        })
        .filter_map(|e| {
            let serves = |p: &str| e.endpoints.iter().flatten().any(|ep| ep == p);
            let api = if e.id.starts_with(ANTHROPIC) && serves(MESSAGES) {
                Api::Messages
            } else if serves(RESPONSES) {
                Api::Responses
            } else {
                return None;
            };
            Some(Offer {
                name: e.name.unwrap_or_else(|| e.id.clone()),
                id: e.id,
                api,
                window: e.context_length,
            })
        })
        .collect();
    if offers.is_empty() {
        return Err(format!("{MODELS_URL} lists no agent models"));
    }
    Ok(offers)
}
