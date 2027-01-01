mod content;
mod event;
#[doc(hidden)]
pub mod image_reference;
mod item;
mod tool;

pub use content::{
    AgentMessageContent, ContentItem, FunctionOutputBody, FunctionOutputContent,
    InternalMessageMetadata, ItemStatus, LocalShellAction, LocalShellExecAction, LocalShellStatus,
    MessagePhase, MessageRole, OutputTextAnnotation, OutputTextLogprob, OutputTextTopLogprob,
    ReasoningContent, ReasoningSummary, ToolCaller, WebSearchAction,
};
pub use event::{
    CompletedResponse, InputTokenDetails, OutputTokenDetails, ResponseEvent, ServerEvent, Usage,
    WarmupResponse, WarmupServerEvent,
};
pub use image_reference::{ImageReference, valid_image_file_id};
pub use item::{ConfigurationUpdateReasoning, ResponseItem, ResponseItemId};
pub use tool::{
    CustomToolFormat, JsonSchema, JsonValue, LazySchema, StaticSchema, StrictJsonSchema,
    ToolDefinition, compact_json, compact_json_length,
};

pub(crate) const fn is_false(value: &bool) -> bool {
    !*value
}
