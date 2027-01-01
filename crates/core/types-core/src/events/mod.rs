mod data;
mod observed;
mod payload;
mod wire;

#[doc(inline)]
pub use data::OpenAiEvent;
#[doc(inline)]
pub use data::{
    AcceptedInput, AgentEventData, AssistantDelta, AssistantEvent, AssistantMessage,
    CompactionCompleted, CompactionFailed, CompactionStarted, ContextEvent, ContextNotice,
    EventUsage, ModelCallCompleted, ModelCallContextWindow, ModelCallFailed, ModelCallPipeline,
    ModelCallStarted, ModelCallTiming, ModelEvent, ModelWarmupCompleted, ModelWarmupFailed,
    ModelWarmupStarted, ReasoningEvent, ReasoningSummaryDelta, RunError, RunEvent, RunMetrics,
    RunNotice, RunStarted, RunStatus, RunSteered, RunTerminal, TextDeltaRef, ToolCall, ToolEvent,
    ToolInputDelta, ToolNotification, ToolResultEvent, ToolStatus, TransportEvent,
};
pub use observed::{
    AssistantText, AssistantTextUpdate, MessagePhases, ModelRetries, Retry, Shown, Streaming,
};
pub use payload::{EventPayload, exact_json, exact_raw_value};
pub use wire::{
    AGENT_EVENT_PROTOCOL_VERSION, AgentEvent, AgentEventKind, EventError, ModelCallBilling,
    ModelCallCost, RunFailure, RunFailureKind,
};
