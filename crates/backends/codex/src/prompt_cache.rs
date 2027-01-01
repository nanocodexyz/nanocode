use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
};

use crate::{
    NanocodeError, Result,
    client::{
        Model, Thinking,
        pricing::ServiceTier,
        responses::{RequestProfile, ToolDefinition},
    },
    model::run::ModelCheckpoint,
};
use nanocode_digest::Sha256;
use nanocode_sync::{OnceCell, Swap, SwapOption};

type WarmupEntry = Arc<OnceCell<()>>;
type WarmupEntries = HashMap<[u8; 32], WarmupEntry>;

#[derive(Clone)]
pub(crate) struct ModelPromptCache {
    key: Arc<OnceLock<Arc<str>>>,
    seed: Arc<str>,
    shared: Option<SharedPromptCache>,
    live: Arc<SwapOption<ModelCheckpoint>>,
    request: Arc<SwapOption<(Thinking, ServiceTier)>>,
}

#[derive(Clone, Default)]
pub(crate) struct SharedPromptCache {
    entries: Arc<Swap<WarmupEntries>>,
}

impl ModelPromptCache {
    pub(crate) fn new(
        key: Option<Arc<str>>,
        seed: Arc<str>,
        shared: Option<SharedPromptCache>,
    ) -> Self {
        Self {
            key: Arc::new(key.map_or_else(OnceLock::new, OnceLock::from)),
            seed,
            shared,
            live: Arc::default(),
            request: Arc::default(),
        }
    }

    pub(crate) fn publish_request(&self, thinking: Thinking, service_tier: ServiceTier) {
        self.request.store(Some(Arc::new((thinking, service_tier))));
    }

    pub(crate) fn request(&self) -> Option<(Thinking, ServiceTier)> {
        self.request.load_full().map(|r| *r)
    }

    pub(crate) fn publish_live(&self, checkpoint: Option<ModelCheckpoint>) {
        self.live.store(checkpoint.map(Arc::new));
    }

    pub(crate) fn live(&self) -> Option<ModelCheckpoint> {
        self.live.load().as_deref().cloned()
    }

    pub(crate) fn key(
        &self,
        model: Model,
        tools: &[ToolDefinition],
        instructions: &str,
    ) -> Result<Arc<str>> {
        if let Some(key) = self.key.get() {
            return Ok(Arc::clone(key));
        }
        let derived = if model.is_custom() {
            Arc::clone(&self.seed)
        } else {
            Arc::from(format!(
                "{PREFIX_KEY_TAG}{}",
                prefix_digest(model, tools, instructions)?
            ))
        };
        Ok(Arc::clone(self.key.get_or_init(|| derived)))
    }

    pub(crate) const fn shared(&self) -> Option<&SharedPromptCache> {
        self.shared.as_ref()
    }
}

impl SharedPromptCache {
    pub(crate) async fn entry(
        &self,
        model: Model,
        profile: &RequestProfile,
    ) -> Result<WarmupEntry> {
        let encoded = serde_json::to_vec(&(model, profile.prompt_cache_key(), profile.prefix()))
            .map_err(NanocodeError::SerializePromptPrefix)?;
        let fingerprint = Sha256::digest(&encoded);
        let mut entry = None;
        self.entries.rcu(|entries| {
            let mut entries = WarmupEntries::clone(entries);
            entry = Some(Arc::clone(
                entries.entry(fingerprint).or_insert_with(Arc::default),
            ));
            entries
        });
        Ok(entry.unwrap_or_default())
    }
}

const PREFIX_KEY_TAG: &str = "nanocode-prefix-";

pub(crate) fn is_prefix_key(key: &str) -> bool {
    key.starts_with(PREFIX_KEY_TAG)
}

struct PrefixDigest {
    model: Model,
    tools: Vec<ToolDefinition>,
    instructions: [u8; 32],
    hex: Arc<str>,
}

fn prefix_digest(model: Model, tools: &[ToolDefinition], instructions: &str) -> Result<Arc<str>> {
    static LAST: SwapOption<PrefixDigest> = SwapOption::const_empty();
    let canonicalized = crate::client::responses::tool_schemas_canonicalized();
    let tools = crate::client::responses::canonicalize_tool_definitions(tools.to_vec());
    let instructions_digest = Sha256::digest(instructions.as_bytes());
    if canonicalized
        && let Some(last) = LAST.load().as_deref()
        && last.model == model
        && last.instructions == instructions_digest
        && last.tools == tools
    {
        return Ok(Arc::clone(&last.hex));
    }
    let encoded = serde_json::to_vec(&(model.as_str(), &tools, instructions))
        .map_err(NanocodeError::SerializePromptPrefix)?;
    let hex: Arc<str> = Sha256::digest(&encoded)[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
        .into();
    if canonicalized {
        LAST.store(Some(Arc::new(PrefixDigest {
            model,
            tools,
            instructions: instructions_digest,
            hex: Arc::clone(&hex),
        })));
    }
    Ok(hex)
}
