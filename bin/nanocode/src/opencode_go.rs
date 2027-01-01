use std::sync::Arc;

use nanocode::{ClaudeModel, HarnessFamily, ModelSelection, claude::ClaudeClient};
use nanocode_http::types::header::{AUTHORIZATION, HeaderMap};
use nanocode_sync::SetOnce;

use crate::custom_endpoint::{
    bearer_header, codex_selection, env, fetch_json, listed_offers, save_env_key, saved,
    saved_path, spawn_listing, wait_listing,
};

const KEY: &str = "OPENCODE_API_KEY";
const SAVED_KEY: &str = "opencode-api-key";
const MODELS_URL: &str = "https://opencode.ai/inference/go/v1/models";
const MESSAGES_URL: &str = "https://opencode.ai/inference/go/anthropic/v1/messages";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Api {
    ChatCompletions,
    Responses,
    Messages,
}

pub(crate) struct Offer {
    id: String,
    name: String,
    api: Api,
    window: Option<u64>,
    monthly: Option<u64>,
}

type Listing = Arc<SetOnce<Result<Vec<Offer>, String>>>;

#[derive(Clone)]
enum Credential {
    Key(Arc<str>),
    Login(Arc<crate::opencode_console::Console>),
}

#[derive(Clone)]
pub(crate) struct OpenCodeGo {
    credential: Credential,
    listing: Listing,
}

impl OpenCodeGo {
    pub(crate) const NAME: &str = "opencode-go";
    pub(crate) const PREFIX: &str = "opencode-go/";
    pub(crate) const ABOUT: &str = "models your OpenCode Go subscription serves";

    fn auth(&self) -> nanocode::codex::OpenAiAuth {
        match &self.credential {
            Credential::Key(key) => nanocode::codex::OpenAiAuth::api_key(Arc::clone(key)),
            Credential::Login(console) => console.openai_auth(),
        }
    }

    pub(crate) fn chat(&self) -> nanocode::codex::OpenAiBuilder {
        nanocode::OpenAi::builder(self.auth())
            .chat_gateway(nanocode::codex::transport::ChatGateway::opencode_go())
    }

    pub(crate) fn responses(&self) -> nanocode::codex::OpenAiBuilder {
        nanocode::OpenAi::builder(self.auth())
            .responses_gateway(nanocode::codex::transport::ResponsesGateway::opencode_go())
    }

    pub(crate) fn claude(&self) -> Result<ClaudeClient, String> {
        let http = ClaudeClient::http_client();
        match &self.credential {
            Credential::Key(key) => {
                let mut headers = HeaderMap::new();
                headers.insert(AUTHORIZATION, bearer_header(key, KEY)?);
                Ok(ClaudeClient::with_auth_headers(
                    http,
                    MESSAGES_URL.to_owned(),
                    headers,
                ))
            }
            Credential::Login(console) => Ok(ClaudeClient::with_auth_headers(
                http,
                MESSAGES_URL.to_owned(),
                HeaderMap::new(),
            )
            .with_http_layer(console.bearer_layer())),
        }
    }

    pub(crate) async fn load(&self) -> Result<(), String> {
        wait_listing(&self.listing).await
    }

    fn offers(&self) -> Result<&[Offer], String> {
        listed_offers(&self.listing, "OpenCode Go models", MODELS_URL)
    }

    fn offer(&self, id: &str) -> Option<&Offer> {
        self.offers().ok()?.iter().find(|o| o.id == id)
    }

    pub(crate) fn api(&self, id: &str) -> Option<Api> {
        self.offer(id).map(|o| o.api)
    }

    pub(crate) fn window(&self, id: &str) -> Option<u64> {
        self.offer(id)?.window
    }

    pub(crate) fn model(&self, id: &str) -> Result<ModelSelection, String> {
        let offers = self.offers()?;
        let offer = offers.iter().find(|o| o.id == id).ok_or_else(|| {
            format!(
                "OpenCode Go serves no agent model {id:?}; it serves {}",
                offers
                    .iter()
                    .map(|o| o.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;
        Ok(Self::selection(offer))
    }

    fn selection(offer: &Offer) -> ModelSelection {
        match offer.api {
            Api::Messages => match offer.id.parse::<ClaudeModel>() {
                Ok(m) => ModelSelection::Claude(m),
                Err(_) => ModelSelection::new(HarnessFamily::Claude, &offer.id),
            },
            Api::ChatCompletions | Api::Responses => codex_selection(&offer.id),
        }
    }

    pub(crate) fn group(&self) -> Result<Vec<(ModelSelection, Option<String>)>, String> {
        Ok(self
            .offers()?
            .iter()
            .map(|o| {
                let api = match o.api {
                    Api::ChatCompletions => "chat completions",
                    Api::Responses => "responses",
                    Api::Messages => "messages",
                };
                let about = [
                    (o.name != o.id).then(|| o.name.clone()),
                    Some(api.to_owned()),
                    o.monthly.map(|d| format!("{d} USD a month on Go")),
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
    let credential = match env(KEY) {
        Some(key) => {
            save_env_key(&path, KEY, &key);
            Credential::Key(Arc::from(key))
        }
        None => match crate::opencode_console::Console::saved()? {
            Some(console) => Credential::Login(console),
            None => match saved(&path)? {
                Some(key) => Credential::Key(Arc::from(key)),
                None => return Ok(clients),
            },
        },
    };
    if let Credential::Key(key) = &credential {
        bearer_header(key, KEY)?;
    }
    let listing = spawn_listing("nanocode-opencode-go", "OpenCode Go models", list)?;
    Ok(clients.opencode_go(OpenCodeGo {
        credential,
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
        recommended_api: Option<String>,
        limit: Option<Limit>,
        go: Option<Go>,
    }
    #[derive(serde::Deserialize)]
    struct Limit {
        context: Option<u64>,
    }
    #[derive(serde::Deserialize)]
    struct Go {
        monthly_usage: Option<Usage>,
    }
    #[derive(serde::Deserialize)]
    struct Usage {
        go: Option<u64>,
    }
    let list: List = fetch_json(MODELS_URL, "OpenCode Go models", false, None)?;
    let offers: Vec<Offer> = list
        .data
        .into_iter()
        .filter_map(|e| {
            let api = match e.recommended_api.as_deref()? {
                "chat-completions" => Api::ChatCompletions,
                "responses" => Api::Responses,
                "messages" => Api::Messages,
                _ => return None,
            };
            Some(Offer {
                name: e.name.unwrap_or_else(|| e.id.clone()),
                id: e.id,
                api,
                window: e.limit.and_then(|l| l.context),
                monthly: e.go.and_then(|g| g.monthly_usage).and_then(|u| u.go),
            })
        })
        .collect();
    if offers.is_empty() {
        return Err(format!("{MODELS_URL} lists no agent models"));
    }
    Ok(offers)
}
