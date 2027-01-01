#![deny(rustdoc::broken_intra_doc_links)]

#[cfg(all(target_family = "wasm", not(target_os = "unknown")))]
compile_error!(
    "nanocode-runtime supports browser/JavaScript WebAssembly      (`wasm32-unknown-unknown`), not WASI targets"
);

extern crate self as nanocode_runtime;

mod agent;
pub mod builtin_tools;
pub mod client;
pub mod durability;
mod error;
pub mod formats;
mod model;
mod prompt_cache;
mod reasoning;
mod registration;
mod runtime;
mod service_tier_serde;
pub mod session;
#[doc(hidden)]
pub mod sim;

pub mod usage {
    pub use nanocode_agent_core::usage::*;
}

pub mod execution {
    pub use crate::agent::execution::*;
}

#[doc(hidden)]
pub mod backend {
    pub use crate::agent::backend::*;
    pub use crate::agent::{AgentOwner, adopt};
    pub use crate::session::TurnBoundary;
}

pub use crate::client::{
    Model, OpenAi, OpenAi as Codex, PromptCacheRetention, PromptCacheTtl, ReasoningMode,
    ReasoningSummary, ResponseError, ResponseErrorKind, Thinking, events::AgentEvents,
    transport::anthropic::is_anthropic_model,
};
pub use agent::{
    Agent, AgentHandle, AgentSessionContext, BuilderBackend, CodexBuilder, ExecutionEnvironment,
    PromptRequest, PromptRoute, SpawnOptions, Turn, TurnControl, TurnResult, WeakAgent,
    checkpoint::CodexCheckpointExt,
};
pub use error::{CompactionRecovery, ErrorExt, ExecutionPolicyDisposition, NanocodeError, Result};
#[doc(hidden)]
pub use model::developer_context_for_sim;
pub use nanocode_agent_core::{
    ClaudeModel, HarnessFamily, ModelCapabilities, ModelSelection, ModelTransport,
};
pub use nanocode_tool_host::{Tool, Tools, deadline::Deadline, tool};
pub use runtime::CodexHarness;
pub use session::{
    Capabilities, ForkPoint, ForkRequest, Lineage, Mutability, Origin, Persistence,
    SessionCheckpoint, SessionInfo,
};
pub use usage::{
    CostStatus, EstimatedUsdCost, ReportedTurnUsage, ServiceTier, TurnUsage, UsdAmount,
};

pub mod events {
    pub use crate::client::events::{
        AcceptedInput, AgentEvent, AgentEventData, AgentEventKind, AgentEventPublisher,
        AgentEventTiming, AgentEvents, AssistantDelta, AssistantEvent, AssistantMessage,
        CompactionCompleted, CompactionFailed, CompactionStarted, ContextEvent, EventError,
        EventUsage, ModelCallCompleted, ModelCallContextWindow, ModelCallFailed, ModelCallPipeline,
        ModelCallStarted, ModelCallTiming, ModelEvent, ModelWarmupCompleted, ModelWarmupFailed,
        ModelWarmupStarted, OpenAiEvent, ReasoningEvent, ReasoningSummaryDelta, RunError, RunEvent,
        RunMetrics, RunNotice, RunStarted, RunStatus, RunSteered, RunTerminal, TimedAgentEvent,
        ToolCall, ToolEvent, ToolInputDelta, ToolNotification, ToolResultEvent, ToolStatus,
        TransportEvent, monotonic_now_ns,
    };
    pub use crate::client::responses::AgentMessageContent;
}

pub mod input {
    pub use crate::client::{
        ImageDetail, Prompt, PromptInput, PromptMessage, PromptMessageRole, UserInput,
        responses::{AgentMessageContent, ContentItem},
    };
}

#[cfg(not(target_family = "wasm"))]
pub mod transport {
    pub use crate::client::{
        responses::RequestProfile,
        tower::{
            DefaultResponsesService, ResponsesAttempt, ResponsesAttemptKind, ResponsesClient,
            ResponsesRetryPolicy, ResponsesServiceError, ResponsesServiceResponse,
        },
        transport::{ResponsesHistory, ResponsesTransport},
    };
    pub use crate::error::ResponsesError;
}

pub mod tools {
    pub use crate::__private;
    #[cfg(not(target_family = "wasm"))]
    pub use crate::builtin_tools::{WorkspaceTools, workspace_runtime};
    pub use crate::builtin_tools::{apply_patch, extensions, standard};
    #[doc(inline)]
    pub use nanocode_code_mode::{CodeModeToolObservation, CodeModeToolset};
    pub use nanocode_tool_host::*;
}

#[doc(hidden)]
pub mod __private {
    pub use nanocode_tool_host::__private::*;

    fn sort_definitions(definitions: &mut [nanocode_tools::ToolDefinition]) {
        definitions.sort_by_key(|definition| match definition.name() {
            "exec" | "wait" => 0,
            "exec_command" => 1,
            "write_stdin" => 2,
            "update_plan" => 3,
            "apply_patch" => 4,
            "view_image" => 5,
            _ => 6,
        });
    }

    pub fn model_contract(
        runtime: &nanocode_tool_host::runtime::ToolRuntime,
        session_id: &str,
    ) -> (Vec<nanocode_tools::ToolDefinition>, Vec<(String, String)>) {
        let (mut definitions, summaries) =
            nanocode_tool_host::__private::model_contract(runtime, session_id);
        sort_definitions(&mut definitions);
        (definitions, summaries)
    }

    pub fn try_model_contract(
        runtime: &nanocode_tool_host::runtime::ToolRuntime,
        session_id: &str,
    ) -> std::result::Result<(Vec<nanocode_tools::ToolDefinition>, Vec<(String, String)>), String>
    {
        let (mut definitions, summaries) =
            nanocode_tool_host::__private::try_model_contract(runtime, session_id)?;
        sort_definitions(&mut definitions);
        Ok((definitions, summaries))
    }
}
