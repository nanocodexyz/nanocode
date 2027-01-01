use std::{collections::VecDeque, path::PathBuf, sync::Arc};

use crate::client::{
    __private::{EventSink, ModelConfig, ResponsesServiceFactory, into_openai_parts},
    Model, OpenAi, Prompt, ReasoningMode, ResponseError, Thinking,
    auth::OpenAiAuthMode,
    events::AgentEvents,
    pricing::ServiceTier,
    session::SessionId,
    tower::{
        ResponsesAttempt, ResponsesClient, ResponsesServiceResponse, Service,
        StandardServiceFactory,
    },
    transport::{ResponsesHistory, ResponsesTransport, TransportStats},
};
use crate::model::run::{
    CancelKind, CompletedModelTurn, HistoryCheckpoint, ModelCheckpoint, ModelCompactOutcome,
    ModelRun, ModelTurnOutcome, PreparedCheckpoint, TurnEnding, TurnSteering, prepare_checkpoint,
    prepare_history_checkpoint, prepare_resumed_checkpoint,
};
use crate::prompt_cache::{ModelPromptCache, SharedPromptCache};
use crate::session::{
    Capabilities, CommittedSession, ForkRequest, Lineage, Persistence, SessionCheckpoint,
    SessionInfo, SessionResume, SessionSnapshot, TurnBoundary,
};
use crate::{NanocodeError, Result, usage::TurnUsage};
use nanocode_sync::{mpsc, oneshot, watch};
use nanocode_tool_host::{Tools, ToolsBuildError, image::ImageHistory};
use nanocode_trace::{Instrument, info, info_span};

const COMMAND_CAPACITY: usize = 8;

type ToolsFactory =
    Arc<dyn Fn(AgentHandle) -> std::result::Result<Tools, ToolsBuildError> + Send + Sync>;

type SpawnObserver = dyn Fn(&str) + Send + Sync;

enum InitialResume {
    Exact(Box<ModelCheckpoint>),
    History(Box<HistoryCheckpoint>),
}

impl InitialResume {
    fn from_resume(resume: SessionResume) -> Self {
        let SessionResume {
            lineage_id,
            prompt_cache_key,
            workspace,
            canonical_context,
            history,
            client_authored,
            context_baseline,
            reasoning,
            force_compaction,
            checkpoint,
            ..
        } = resume;
        checkpoint.map_or_else(
            || {
                Self::History(Box::new(HistoryCheckpoint {
                    workspace,
                    provider_session_id: lineage_id,
                    canonical_context,
                    history,
                    client_authored,
                    prompt_cache_key,
                    context_baseline,
                    reasoning,
                    force_compaction,
                }))
            },
            |checkpoint| Self::Exact(Box::new(checkpoint)),
        )
    }

    fn provided_by(self, provider_session_id: Arc<str>) -> Self {
        match self {
            Self::Exact(mut checkpoint) => {
                checkpoint.adopt_provider_session(provider_session_id);
                Self::Exact(checkpoint)
            }
            Self::History(mut resume) => {
                resume.provider_session_id = provider_session_id;
                Self::History(resume)
            }
        }
    }

    fn workspace(&self) -> &str {
        match self {
            Self::Exact(checkpoint) => checkpoint.workspace(),
            Self::History(resume) => &resume.workspace,
        }
    }
}

#[derive(Clone)]
enum ToolsConfiguration {
    Shared(Tools),
    PerAgent(ToolsFactory),
}

impl ToolsConfiguration {
    fn materialize(&self, agent_handle: AgentHandle) -> Result<Tools> {
        let tools = match self {
            Self::Shared(tools) => Ok(tools.clone()),
            Self::PerAgent(factory) => factory(agent_handle).map_err(NanocodeError::from),
        }?;
        crate::builtin_tools::validate_tool_selection(tools).map_err(Into::into)
    }
}

pub(super) const fn apply_stateless_http(config: &mut ModelConfig) {
    config.responses_transport = ResponsesTransport::Https;
    config.responses_history = ResponsesHistory::FullReplay;
    config.store_responses = false;
    config.websocket_warmup = false;
}

pub mod backend;
mod builder;
pub mod checkpoint;
mod context_source;
mod driver;
pub mod execution;
mod executor;
mod handle;
mod spawn;
mod turn;

pub use backend::BuilderBackend;
pub use builder::CodexBuilder;
pub use context_source::ExecutionEnvironment;
#[doc(hidden)]
pub use nanocode_agent_core::backend::{AgentOwner, adopt};
pub use nanocode_agent_core::{
    Agent, AgentHandle, AgentSessionContext, PromptRequest, PromptRoute, SpawnOptions, Turn,
    TurnControl, TurnResult, WeakAgent,
};

use backend::{BackendRuntime, LocalLifecycle};
use builder::{CodexCompatibility, PromptCacheConfig, PromptCacheKey};
use checkpoint::{CheckpointSource, ChildState, is_stateless_http};
pub(crate) use context_source::ContextSource;
use context_source::ContextSourceConfig;
use driver::{AgentDriver, AgentOrigin, BranchSpawner, DriverShutdown, PromptCacheKeyMode};
use execution::{Execution, ExecutionConfig};
pub(crate) use execution::{ExecutionStep, ExecutionSteps};
pub(crate) use executor::{AgentFactory, AgentSend, ResponsesClientBox};
use executor::{ServiceFactory, spawn_driver};
use handle::request_command;
use spawn::{build_agent, spawn_agent_driver, validate};
use turn::{
    Command, ExecutionOperation, ForkFrom, PromptRouteKind, QueuedState, QueuedTurn, TurnKey,
};
