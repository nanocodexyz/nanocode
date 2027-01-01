#![deny(rustdoc::broken_intra_doc_links)]

#[cfg(all(target_family = "wasm", not(target_os = "unknown")))]
compile_error!(
    "nanocode-backend-codex-client supports native targets and hosted wasm*-unknown-unknown targets; WASI is not yet supported"
);

use crate as client;

pub mod auth;
mod openai;
pub mod responses;
mod route;
pub mod session;
#[doc(hidden)]
pub mod sim;
pub mod tower;
pub mod transport;

pub mod events {
    pub use nanocode_types::events::stream::EventSink;
    pub use nanocode_types::events::*;
}

pub mod pricing {
    pub use nanocode_types::pricing::*;
}

#[cfg(not(target_family = "wasm"))]
pub mod tls {
    pub use nanocode_tls::*;
}

pub mod tools {
    pub use nanocode_types::tools::*;
}

#[doc(hidden)]
pub use auth::{OpenAiAuth, OpenAiAuthError, OpenAiAuthMode, OpenAiAuthSnapshot};
pub use client::session::compaction::auto_compact_token_limit;
#[doc(hidden)]
pub use events::{AgentEventKind, EventError, monotonic_now_ns, stream::EventSink};
pub use nanocode_types::*;
pub use openai::{
    CyberAccessProgram, OpenAiError, PromptCacheRetention, PromptCacheTtl, ReasoningSummary,
};
#[doc(hidden)]
pub use openai::{ModelConfig, PersistentTurnBudget};
#[doc(hidden)]
pub use pricing::{CostStatus, EstimatedUsdCost};
pub use responses::{
    ContentItem, FunctionOutputBody, FunctionOutputContent, MessagePhase, MessageRole,
    ResponseEvent, ResponseItem, ResponseItemId, ToolDefinition, Usage,
};
pub use route::ModelRoute;
pub use session::{
    CompletedResponse, Response, ResponseError, ResponseErrorKind, ResponseTurn, Session,
    SessionBuildError, SessionBuilder,
};
#[doc(hidden)]
pub use tower::{
    DefaultResponsesService, ResponsesClient, ResponsesRetryPolicy, ResponsesServiceError,
    attempt::{
        ResponsesAttempt, ResponsesAttemptFactory, ResponsesOutput, ResponsesServiceResponse,
        TransportStats,
    },
    service::ResponsesService,
};
#[doc(hidden)]
pub use transport::{
    EncodedRequest, ResponsesError, ResponsesHistory, ResponsesTransport, RetryAdvice, RetryAfter,
};

pub(crate) use tower::{attempt, call, middleware, service, service_error, stream};
#[cfg(not(target_family = "wasm"))]
pub(crate) use transport::connector;
pub(crate) use transport::{http, socket, telemetry};

#[doc(hidden)]
pub mod __private {
    pub use crate::client::{
        events::stream::EventSink,
        openai::{
            CallerServiceFactory, LayeredServiceFactory, ModelConfig, ResponsesServiceFactory,
            StandardServiceFactory, apply_mode_defaults, validate,
        },
        session::{
            context::{
                ContextManager, assign_missing_response_item_id, responses_lite_request_prefix,
                shared_request_prefix,
            },
            state::{
                ManagedSessionState, ManagedSessionStateError, RejectedRequestRepair,
                RequestHistory,
            },
        },
        tower::attempt::{ResponsesAttemptFactory, TransportFallback},
        tower::stream::{decode_incomplete_end_turn_for_sim, final_message_for_sim},
    };

    pub mod compaction {
        pub use crate::client::session::compaction::{
            SUMMARIZATION_PROMPT, auto_compact_token_limit, context_window_compact_token_limit,
            default_auto_compact_token_limit, install_history, local_trigger, remote_compaction,
            trigger, trigger_for, trim_tool_outputs_to_fit_context_window,
        };
    }
}

pub const COMPACT_PROMPT: &str = include_str!("../prompts/compact.md");
