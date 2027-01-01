use std::{error::Error, fmt, future::Future, pin::Pin, sync::Arc};

use nanocode_tool_contracts::{CellGate, SharedHistory, ToolSettings};
use nanocode_types_core::{
    PromptInput,
    responses::{ContentItem, ResponseItem},
};
use serde::{Deserialize, Serialize};
use serde_json::{
    Value,
    value::{RawValue, to_raw_value},
};

use crate::{ToolContext, ToolDefinition, ToolInput, ToolOutput, ToolOutputBody};

#[allow(
    clippy::unused_async,
    reason = "embedded image preparation runs inline"
)]
pub async fn prepare_user_input(input: &PromptInput) -> Vec<ContentItem> {
    crate::image::prepare_embedded_user_input(input)
}

#[allow(
    clippy::unused_async,
    reason = "embedded image preparation runs inline"
)]
pub async fn prepare_output_images(output: &mut ToolOutputBody) {
    crate::image::prepare_embedded_output_images(output);
}

#[derive(Clone)]
pub struct OwnedToolContext {
    pub instruction_revision: Option<u64>,
    pub model: String,
    pub session_id: String,
    pub root_session_id: Option<String>,
    pub call_id: String,
    pub turn_id: Option<Arc<str>>,
    pub history: Arc<SharedHistory>,
    pub output_token_budget: usize,
    pub host_context: Option<Arc<str>>,
    pub tool_settings: ToolSettings,
    pub cell_gate: Option<Arc<dyn CellGate>>,
    pub deferred_output: bool,
}

pub(crate) fn shared_history(context: ToolContext<'_>) -> Arc<SharedHistory> {
    context.shared_history().map_or_else(
        || Arc::new(SharedHistory::new(Arc::new(context.history().to_vec()))),
        Arc::clone,
    )
}

impl OwnedToolContext {
    #[must_use]
    pub fn new(
        model: impl Into<String>,
        session_id: impl Into<String>,
        call_id: impl Into<String>,
        history: Arc<Vec<ResponseItem>>,
        output_token_budget: usize,
    ) -> Self {
        Self {
            instruction_revision: None,
            model: model.into(),
            session_id: session_id.into(),
            root_session_id: None,
            call_id: call_id.into(),
            turn_id: None,
            history: Arc::new(SharedHistory::new(history)),
            output_token_budget,
            host_context: None,
            tool_settings: ToolSettings::DEFAULT,
            cell_gate: None,
            deferred_output: false,
        }
    }

    #[must_use]
    pub fn with_history(mut self, history: Arc<SharedHistory>) -> Self {
        self.history = history;
        self
    }

    #[must_use]
    pub fn from_context(context: ToolContext<'_>) -> Self {
        Self {
            instruction_revision: context.instruction_revision(),
            model: context.model().into(),
            session_id: context.session_id().into(),
            root_session_id: Some(context.root_session_id().into()),
            call_id: context.call_id().into(),
            turn_id: context.turn_id().map(Arc::from),
            history: shared_history(context),
            output_token_budget: context.output_token_budget(),
            host_context: context.host_context().map(Arc::from),
            tool_settings: context.tool_settings(),
            cell_gate: context.cell_gate().cloned(),
            deferred_output: context.deferred_output(),
        }
    }

    #[must_use]
    pub fn as_context(&self) -> ToolContext<'_> {
        let context = ToolContext::new(
            &self.model,
            &self.session_id,
            &self.call_id,
            &[],
            self.output_token_budget,
        )
        .with_shared_history(&self.history)
        .with_root_session_id(self.root_session_id.as_deref())
        .with_instruction_revision(self.instruction_revision)
        .with_host_context(self.host_context.as_deref())
        .with_turn_id(self.turn_id.as_deref())
        .with_tool_settings(self.tool_settings)
        .with_cell_gate(self.cell_gate.as_ref());
        if self.deferred_output {
            context.with_deferred_output()
        } else {
            context
        }
    }

    #[must_use]
    pub const fn with_deferred_output(mut self, deferred_output: bool) -> Self {
        self.deferred_output = deferred_output;
        self
    }

    #[must_use]
    pub fn with_cell_gate(mut self, cell_gate: Option<Arc<dyn CellGate>>) -> Self {
        if cell_gate.is_some() {
            self.cell_gate = cell_gate;
        }
        self
    }

    #[must_use]
    pub fn with_root_session_id(mut self, root_session_id: Option<String>) -> Self {
        self.root_session_id = root_session_id;
        self
    }

    #[must_use]
    pub const fn with_instruction_revision(mut self, revision: Option<u64>) -> Self {
        self.instruction_revision = revision;
        self
    }

    #[must_use]
    pub fn with_turn_id(mut self, turn_id: Option<Arc<str>>) -> Self {
        self.turn_id = turn_id;
        self
    }

    #[doc(hidden)]
    #[must_use]
    pub fn with_host_context(mut self, host_context: Option<Arc<str>>) -> Self {
        self.host_context = host_context;
        self
    }

    #[must_use]
    pub const fn with_tool_settings(mut self, tool_settings: ToolSettings) -> Self {
        self.tool_settings = tool_settings;
        self
    }

    pub const fn with_output_token_budget(mut self, output_token_budget: usize) -> Self {
        self.output_token_budget = output_token_budget;
        self
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CodeModeCell {
    pub origin_call_id: String,
    pub running: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct JobNotices {
    pub busy: bool,
    pub notices: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CodeModeExecution {
    pub cell: Option<CodeModeCell>,
    pub output: ToolOutputBody,
    pub success: bool,
    #[serde(default)]
    pub nested_calls: Vec<NestedToolCall>,
    #[serde(default)]
    pub notifications: Vec<CodeModeNotification>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

impl CodeModeExecution {
    pub(crate) fn failed(wall_time: f64, message: &str, nested_calls: Vec<NestedToolCall>) -> Self {
        Self {
            cell: None,
            output: ToolOutputBody::Text(format!(
                "Script failed\nWall time {wall_time:.1} seconds\nOutput:\n{message}"
            )),
            success: false,
            nested_calls,
            notifications: Vec::new(),
            truncated: false,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CodeModeNotification {
    pub call_id: String,
    pub text: String,
}

impl CodeModeNotification {
    pub fn new(call_id: &str, text: String) -> Self {
        Self {
            call_id: call_id.to_owned(),
            text,
        }
    }
}

pub enum CodeModeUpdate<'a> {
    NestedCallStarted {
        call_id: &'a str,
        name: &'a str,
        input: &'a Value,
    },
    NestedCallCompleted(&'a NestedToolCall),
    Notification(&'a CodeModeNotification),
}

pub trait CodeModeObserver: Send {
    fn update(&mut self, update: CodeModeUpdate<'_>);
    fn completed(&mut self) {}
    fn cell_terminated(&mut self, _origin_call_id: &str, _output: &str) {}
    fn yield_extended(&mut self, _remaining: std::time::Duration) {}
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NestedToolCall {
    pub call_id: String,
    pub name: String,
    pub input: Value,
    pub output: ToolOutputBody,
    pub structured_result: Value,
    pub success: bool,
    pub started_after_ns: u64,
    pub duration_ns: u64,
    #[serde(default)]
    pub metadata: Option<Box<RawValue>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub settled_after_script: bool,
}

#[cfg(not(target_family = "wasm"))]
pub type HostFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[cfg(target_family = "wasm")]
pub type HostFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DeliveryState {
    Unknown,
    Unsent,
    Unrecorded,
}

#[derive(Debug)]
pub struct CodeModeHostError {
    message: Box<str>,
    delivery: DeliveryState,
    refused: Box<[u64]>,
}

impl CodeModeHostError {
    fn with(message: impl Into<String>, delivery: DeliveryState, refused: Box<[u64]>) -> Self {
        Self {
            message: message.into().into_boxed_str(),
            delivery,
            refused,
        }
    }

    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self::with(message, DeliveryState::Unknown, Box::default())
    }

    #[must_use]
    pub fn unsent(message: impl Into<String>) -> Self {
        Self::with(message, DeliveryState::Unsent, Box::default())
    }

    #[must_use]
    pub fn unrecorded(message: impl Into<String>) -> Self {
        Self::with(message, DeliveryState::Unrecorded, Box::default())
    }

    #[must_use]
    pub fn refused(message: impl Into<String>, ids: Vec<u64>) -> Self {
        Self::with(message, DeliveryState::Unknown, ids.into_boxed_slice())
    }

    #[must_use]
    pub const fn message(&self) -> &str {
        &self.message
    }

    #[must_use]
    pub const fn is_unsent(&self) -> bool {
        matches!(
            self.delivery,
            DeliveryState::Unsent | DeliveryState::Unrecorded
        )
    }

    #[must_use]
    pub const fn is_unrecorded(&self) -> bool {
        matches!(self.delivery, DeliveryState::Unrecorded)
    }

    #[must_use]
    pub fn refused_requests(&self) -> &[u64] {
        &self.refused
    }
}

impl fmt::Display for CodeModeHostError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for CodeModeHostError {}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum EmbeddedToolMode {
    #[default]
    Code,
    CodeOnly,
    Direct,
}

pub const AUTO: &str = "auto";

pub const COPY_HOST_TOOL: &str = "__nanocode_copy";

pub trait HandCalls: Send + Sync + 'static {
    fn here(&self, hand: &str) -> bool;

    fn auto(&self, _tool: &str) -> bool {
        false
    }

    fn call<'a>(
        &'a self,
        hand: &'a str,
        name: &'a str,
        input: Value,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, ToolOutput>;

    fn recover<'a>(
        &'a self,
        _hand: &'a str,
        _context: ToolContext<'a>,
    ) -> HostFuture<'a, Option<ToolOutput>> {
        Box::pin(async { None })
    }

    fn call_once<'a>(
        &'a self,
        hand: &'a str,
        name: &'a str,
        input: Value,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, ToolOutput> {
        self.call(hand, name, input, context)
    }

    fn copy<'a>(
        &'a self,
        _from_hand: Option<&'a str>,
        _from_path: &'a str,
        _to_hand: Option<&'a str>,
        _to_path: &'a str,
        _context: ToolContext<'a>,
    ) -> HostFuture<'a, ToolOutput> {
        Box::pin(async { ToolOutput::error("cross-hand copy is not available in this host") })
    }
}

#[must_use]
pub fn declares_hand(definition: &ToolDefinition) -> bool {
    definition
        .parameters()
        .is_some_and(|schema| schema.as_value()["properties"].get("hand").is_some())
}

#[must_use]
pub fn host_owned_name(name: &str) -> bool {
    matches!(name, "exec" | "wait")
}

#[must_use]
pub fn tool_panicked() -> ToolOutput {
    ToolOutput::error("aborted")
}

#[must_use]
pub fn tool_not_available(name: &str) -> ToolOutput {
    let message = format!(
        "TOOL_NOT_AVAILABLE: Tool \"{name}\" is not available in this Code Mode execution. Check ALL_TOOLS for callable names. A tool exposed directly by the host may need to be called through its direct tool entry instead. Nothing ran; calling this name again fails the same way, so don't retry it."
    );
    ToolOutput::error(message.clone()).with_structured_result(serde_json::json!({
        "message": message,
        "code": "TOOL_NOT_AVAILABLE",
        "tool": name,
    }))
}

pub fn take_hand(
    declared: bool,
    auto: bool,
    input: Value,
) -> Result<(Value, Option<String>), ToolOutput> {
    let Value::Object(mut fields) = input else {
        return Ok((input, None));
    };
    if declared {
        return Ok((Value::Object(fields), None));
    }
    match fields.remove("hand") {
        None => Ok((Value::Object(fields), auto.then(|| AUTO.to_owned()))),
        Some(Value::String(hand)) => Ok((Value::Object(fields), Some(hand))),
        Some(_) => Err(ToolOutput::error(
            "`hand` must be the name of an attached hand; nothing was dispatched",
        )),
    }
}

pub trait CodeModeHost: Send + Sync + 'static {
    fn tool_mode(&self) -> EmbeddedToolMode {
        EmbeddedToolMode::Code
    }
    fn supports_cells(&self) -> bool {
        false
    }
    fn carries_barrier(&self) -> bool {
        false
    }
    fn wait_with_updates<'a>(
        &'a self,
        _input: &'a str,
        _context: ToolContext<'a>,
        _observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        Box::pin(async {
            Err(CodeModeHostError::new(
                "embedded host does not support resumable cells",
            ))
        })
    }
    fn requires_hand(&self, _session_id: &str) -> bool {
        false
    }
    fn tool_definitions(&self, session_id: &str) -> Result<Vec<ToolDefinition>, CodeModeHostError>;
    fn execute<'a>(
        &'a self,
        source: &'a str,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>>;
    fn execute_with_updates<'a>(
        &'a self,
        source: &'a str,
        context: ToolContext<'a>,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        Box::pin(async move {
            let execution = self.execute(source, context).await?;
            for call in &execution.nested_calls {
                observer.update(CodeModeUpdate::NestedCallStarted {
                    call_id: &call.call_id,
                    name: &call.name,
                    input: &call.input,
                });
                observer.update(CodeModeUpdate::NestedCallCompleted(call));
            }
            Ok(execution)
        })
    }
    fn execute_with_local_tools<'a>(
        &'a self,
        source: &'a str,
        context: ToolContext<'a>,
        tools: Vec<Arc<dyn crate::Tool>>,
        observer: Option<&'a mut dyn CodeModeObserver>,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        Box::pin(async move {
            if !tools.is_empty() {
                return Err(CodeModeHostError::new(
                    "embedded host does not support nested local tools",
                ));
            }
            match observer {
                Some(observer) => self.execute_with_updates(source, context, observer).await,
                None => self.execute(source, context).await,
            }
        })
    }
    fn execute_tool<'a>(
        &'a self,
        name: &'a str,
        _input: ToolInput,
        _context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<ToolOutput, CodeModeHostError>> {
        Box::pin(async move {
            Err(CodeModeHostError::new(format!(
                "direct embedded tool `{name}` is unavailable"
            )))
        })
    }
    fn call<'a>(
        &'a self,
        name: &'a str,
        _input: Value,
        _context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<ToolOutput, CodeModeHostError>> {
        Box::pin(async move {
            Err(CodeModeHostError::new(format!(
                "this host cannot run `{name}` for another hand"
            )))
        })
    }
    fn recover<'a>(
        &'a self,
        _context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<Option<CodeModeExecution>, CodeModeHostError>> {
        Box::pin(async { Ok(None) })
    }
    fn recover_call<'a>(
        &'a self,
        _context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<Option<ToolOutput>, CodeModeHostError>> {
        Box::pin(async { Ok(None) })
    }
    fn adopt<'a>(
        &'a self,
        _context: ToolContext<'a>,
        _tools: Vec<Arc<dyn crate::Tool>>,
    ) -> HostFuture<'a, ()> {
        Box::pin(async {})
    }
    fn recover_with_local_tools<'a>(
        &'a self,
        context: ToolContext<'a>,
        tools: Vec<Arc<dyn crate::Tool>>,
    ) -> HostFuture<'a, Result<Option<CodeModeExecution>, CodeModeHostError>> {
        Box::pin(async move {
            self.adopt(context, tools).await;
            self.recover(context).await
        })
    }
    fn route_hands(&self, _name: &str, _hands: Arc<dyn HandCalls>) {}
    fn describe(&self) -> Option<crate::remote::HandDescription> {
        None
    }
    fn working_directory(&self, _session_id: &str) -> Option<String> {
        self.describe().and_then(|d| d.workspace)
    }
    fn shell(&self, _session_id: &str) -> Option<String> {
        self.describe().and_then(|d| d.environment?.shell)
    }
    fn environment(&self, _session_id: &str) -> Option<crate::remote::HandEnvironment> {
        self.describe().and_then(|d| d.environment)
    }
    fn runs_cells(&self) -> bool {
        true
    }
    fn quiet(&self, _session_id: &str) -> bool {
        false
    }
    fn capabilities(
        &self,
    ) -> HostFuture<'_, Result<Vec<crate::remote::HandCapability>, CodeModeHostError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn notices<'a>(
        &'a self,
        _session_id: &'a str,
        _wait: std::time::Duration,
    ) -> HostFuture<'a, Result<JobNotices, CodeModeHostError>> {
        Box::pin(async { Ok(JobNotices::default()) })
    }
    fn host_info(
        &self,
    ) -> HostFuture<'_, Result<Option<crate::remote::HandHostInfo>, CodeModeHostError>> {
        Box::pin(async { Ok(None) })
    }
    fn request_capability<'a>(
        &'a self,
        name: &'a str,
        _reason: &'a str,
    ) -> HostFuture<'a, Result<crate::remote::HandPermission, CodeModeHostError>> {
        Box::pin(async move {
            Err(CodeModeHostError::new(format!(
                "this hand offers no capability named `{name}`; nothing was requested"
            )))
        })
    }
    fn peer(
        &self,
        _operation: crate::remote::PeerOperation,
    ) -> HostFuture<'_, Result<Value, CodeModeHostError>> {
        Box::pin(async {
            Err(CodeModeHostError::new(
                "this host does not support peer file transfer",
            ))
        })
    }
    fn bind_session(&self, _session_id: &str, _backend: &str) {}
    fn link_session(&self, _session_id: &str, _root_session_id: &str) {}
    fn begin_turn(&self, _session_id: &str) {}
    fn detach_turn(
        &self,
        _session_id: &str,
        _observer: &mut (dyn FnMut(&str) -> Box<dyn CodeModeObserver> + Send),
    ) {
    }
    fn preempt_turn<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        Box::pin(async { Ok(()) })
    }
    fn settle_preempt(&self, _session_id: &str) {}
    fn cancel_turn<'a>(
        &'a self,
        session_id: &'a str,
    ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        self.cancel(session_id)
    }
    fn cancel_turn_with_updates<'a>(
        &'a self,
        session_id: &'a str,
        _observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        self.cancel_turn(session_id)
    }
    fn cancel_with_updates<'a>(
        &'a self,
        session_id: &'a str,
        _observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        self.cancel(session_id)
    }
    fn cancel<'a>(&'a self, _session_id: &'a str) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        Box::pin(async { Ok(()) })
    }
}

impl<T: CodeModeHost + ?Sized> CodeModeHost for Arc<T> {
    fn tool_mode(&self) -> EmbeddedToolMode {
        (**self).tool_mode()
    }
    fn supports_cells(&self) -> bool {
        (**self).supports_cells()
    }
    fn carries_barrier(&self) -> bool {
        (**self).carries_barrier()
    }
    fn quiet(&self, session_id: &str) -> bool {
        (**self).quiet(session_id)
    }
    fn requires_hand(&self, session_id: &str) -> bool {
        (**self).requires_hand(session_id)
    }
    fn tool_definitions(&self, session_id: &str) -> Result<Vec<ToolDefinition>, CodeModeHostError> {
        (**self).tool_definitions(session_id)
    }
    fn execute<'a>(
        &'a self,
        source: &'a str,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        (**self).execute(source, context)
    }
    fn execute_with_updates<'a>(
        &'a self,
        source: &'a str,
        context: ToolContext<'a>,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        (**self).execute_with_updates(source, context, observer)
    }
    fn execute_with_local_tools<'a>(
        &'a self,
        source: &'a str,
        context: ToolContext<'a>,
        tools: Vec<Arc<dyn crate::Tool>>,
        observer: Option<&'a mut dyn CodeModeObserver>,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        (**self).execute_with_local_tools(source, context, tools, observer)
    }
    fn wait_with_updates<'a>(
        &'a self,
        input: &'a str,
        context: ToolContext<'a>,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        (**self).wait_with_updates(input, context, observer)
    }
    fn execute_tool<'a>(
        &'a self,
        name: &'a str,
        input: ToolInput,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<ToolOutput, CodeModeHostError>> {
        (**self).execute_tool(name, input, context)
    }
    fn call<'a>(
        &'a self,
        name: &'a str,
        input: Value,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<ToolOutput, CodeModeHostError>> {
        (**self).call(name, input, context)
    }
    fn recover<'a>(
        &'a self,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<Option<CodeModeExecution>, CodeModeHostError>> {
        (**self).recover(context)
    }
    fn recover_call<'a>(
        &'a self,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<Option<ToolOutput>, CodeModeHostError>> {
        (**self).recover_call(context)
    }
    fn adopt<'a>(
        &'a self,
        context: ToolContext<'a>,
        tools: Vec<Arc<dyn crate::Tool>>,
    ) -> HostFuture<'a, ()> {
        (**self).adopt(context, tools)
    }
    fn recover_with_local_tools<'a>(
        &'a self,
        context: ToolContext<'a>,
        tools: Vec<Arc<dyn crate::Tool>>,
    ) -> HostFuture<'a, Result<Option<CodeModeExecution>, CodeModeHostError>> {
        (**self).recover_with_local_tools(context, tools)
    }
    fn route_hands(&self, name: &str, hands: Arc<dyn HandCalls>) {
        (**self).route_hands(name, hands);
    }
    fn describe(&self) -> Option<crate::remote::HandDescription> {
        (**self).describe()
    }
    fn working_directory(&self, session_id: &str) -> Option<String> {
        (**self).working_directory(session_id)
    }
    fn shell(&self, session_id: &str) -> Option<String> {
        (**self).shell(session_id)
    }
    fn environment(&self, session_id: &str) -> Option<crate::remote::HandEnvironment> {
        (**self).environment(session_id)
    }
    fn runs_cells(&self) -> bool {
        (**self).runs_cells()
    }
    fn capabilities(
        &self,
    ) -> HostFuture<'_, Result<Vec<crate::remote::HandCapability>, CodeModeHostError>> {
        (**self).capabilities()
    }
    fn notices<'a>(
        &'a self,
        session_id: &'a str,
        wait: std::time::Duration,
    ) -> HostFuture<'a, Result<JobNotices, CodeModeHostError>> {
        (**self).notices(session_id, wait)
    }
    fn host_info(
        &self,
    ) -> HostFuture<'_, Result<Option<crate::remote::HandHostInfo>, CodeModeHostError>> {
        (**self).host_info()
    }
    fn request_capability<'a>(
        &'a self,
        name: &'a str,
        reason: &'a str,
    ) -> HostFuture<'a, Result<crate::remote::HandPermission, CodeModeHostError>> {
        (**self).request_capability(name, reason)
    }
    fn peer(
        &self,
        operation: crate::remote::PeerOperation,
    ) -> HostFuture<'_, Result<Value, CodeModeHostError>> {
        (**self).peer(operation)
    }
    fn bind_session(&self, session_id: &str, backend: &str) {
        (**self).bind_session(session_id, backend);
    }
    fn link_session(&self, session_id: &str, root_session_id: &str) {
        (**self).link_session(session_id, root_session_id);
    }
    fn begin_turn(&self, session_id: &str) {
        (**self).begin_turn(session_id);
    }
    fn detach_turn(
        &self,
        session_id: &str,
        observer: &mut (dyn FnMut(&str) -> Box<dyn CodeModeObserver> + Send),
    ) {
        (**self).detach_turn(session_id, observer);
    }
    fn preempt_turn<'a>(
        &'a self,
        session_id: &'a str,
    ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        (**self).preempt_turn(session_id)
    }
    fn settle_preempt(&self, session_id: &str) {
        (**self).settle_preempt(session_id);
    }
    fn cancel_turn<'a>(
        &'a self,
        session_id: &'a str,
    ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        (**self).cancel_turn(session_id)
    }
    fn cancel_turn_with_updates<'a>(
        &'a self,
        session_id: &'a str,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        (**self).cancel_turn_with_updates(session_id, observer)
    }
    fn cancel_with_updates<'a>(
        &'a self,
        session_id: &'a str,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        (**self).cancel_with_updates(session_id, observer)
    }
    fn cancel<'a>(&'a self, session_id: &'a str) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        (**self).cancel(session_id)
    }
}

pub fn nested_tool_input(
    definition: &ToolDefinition,
    name: &str,
    input: Value,
) -> Result<ToolInput, ToolOutput> {
    match definition {
        ToolDefinition::Function { .. } | ToolDefinition::ToolSearch { .. }
            if !input.is_object() =>
        {
            Err(ToolOutput::error(format!(
                "nested function tool {name} requires an object argument"
            )))
        }
        ToolDefinition::Function { .. } | ToolDefinition::ToolSearch { .. } => to_raw_value(&input)
            .map(ToolInput::Function)
            .map_err(|error| ToolOutput::error(format!("failed to encode {name} input: {error}"))),
        ToolDefinition::Custom { .. } => match &input {
            Value::String(input) => Ok(ToolInput::Freeform(input.clone())),
            Value::Object(fields) if fields.len() == 1 => fields
                .get("input")
                .and_then(Value::as_str)
                .map(|input| ToolInput::Freeform(input.to_owned()))
                .ok_or_else(|| {
                    ToolOutput::error(format!(
                        "nested freeform tool {name} requires a string argument or {{ input }}"
                    ))
                }),
            _ => Err(ToolOutput::error(format!(
                "nested freeform tool {name} requires a string argument or {{ input }}"
            ))),
        },
        _ => Err(ToolOutput::error(format!(
            "unsupported nested tool call: {name}"
        ))),
    }
}
