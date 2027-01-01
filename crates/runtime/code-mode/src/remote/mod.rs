mod admission;
mod catalogs;
mod client;
mod compact;
mod executors;
mod frame;
mod hand;
mod message;
mod peer;
#[cfg(not(target_family = "wasm"))]
mod queue;
pub mod wire;

use std::{collections::HashMap, sync::Arc};

use nanocode_sync::Atom;
use nanocode_tool_contracts::ToolSettings;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use admission::{Admission, CatalogError, admit_runtime, read_catalog, read_held_catalog};
pub use catalogs::{
    CATALOG_HEADER, CatalogLease, RemoteCatalogs, bodiless_catalog, catalog_digest,
};
pub use client::{
    CallReply, Carried, LOCAL_CLOSED, PEER_CLOSED, RemoteActivity, RemoteBarrier, RemoteClient,
    RemoteDelivery, RemoteLedger, RemoteLink, RemoteReply, RemoteRequest, ResumedReply,
};
pub use compact::{
    Answers, ReceivedCalls, SentCalls, answer_key, asked_key, encode_output, output_from_wire,
};
pub use executors::{
    CodeModeExecutors, ExecutorReadiness, ExecutorReason, ExecutorSelection, ExecutorSnapshot,
    HandAuthorizer, HandCallDecision, HandRequestDecision, HandRoute, HandsTool,
    PLACEMENT_INSTRUCTIONS, Placement,
};
pub use hand::{
    BRAIN_DISCONNECTED, BusyItem, BusyKind, CALL_CANCELLED, DetachedObservers, ExecutorOptions,
    HandActivity, HandBrain, HandCapabilities, HandConnection, HandCore, HandHost, HandSession,
    HostInfoSource, cut_output_for_sim,
};
#[cfg(not(target_family = "wasm"))]
pub use message::websocket;
pub use message::{MessageLink, MessageWriter, SocketMessage};
pub use peer::{
    PEER_CHUNK_BYTES, PEER_RELAY_CHUNK_BYTES, PEER_RELAY_WINDOW, PEER_TTL_MS, PEER_WIRE_PROTOCOL,
    PeerCommit, PeerCopyRequest, PeerCopyResult, PeerEntryKind, PeerEntryMeta, PeerFrameDecoder,
    PeerFrameEncoder, PeerOperation, PeerPacket, PeerReadReply, PeerReceiveReply, PeerServeReply,
    PeerStatReply, PeerTransport, base64_decode, base64_encode, constant_time_eq, copy_between,
    hex_encode, parse_copy_request, random_token,
};
#[cfg(not(target_family = "wasm"))]
pub use queue::{
    Admit, CommandQueue, Polled, QueueOptions, QueuedCall, Settlement, request_id, serve_queue,
};
pub use wire::{
    WIRE_CHUNK_BYTES_MAX, WIRE_HEADER, WIRE_ZSTD_STREAM, WireDecoder, WireEncoder, negotiate_wire,
};

use crate::{
    Tool, ToolContext, ToolDefinition, ToolOutput,
    embedded::{
        CodeModeExecution, CodeModeHost, CodeModeHostError, CodeModeNotification, CodeModeObserver,
        CodeModeUpdate, EmbeddedToolMode, HandCalls, HostFuture, JobNotices, NestedToolCall,
        OwnedToolContext,
    },
};

#[derive(Clone, Serialize, Deserialize)]
pub struct RemoteContext {
    pub model: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_session_id: Option<String>,
    pub call_id: String,
    pub turn_id: Option<String>,
    #[serde(skip)]
    pub history: Arc<nanocode_tool_contracts::SharedHistory>,
    #[serde(
        serialize_with = "serialize_output_budget",
        deserialize_with = "deserialize_output_budget"
    )]
    pub output_token_budget: usize,
    pub instruction_revision: Option<u64>,
    pub host_context: Option<String>,
    #[serde(default, skip_serializing_if = "ToolSettings::is_default")]
    pub tool_settings: ToolSettings,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deferred_output: bool,
}

fn serialize_output_budget<S: serde::Serializer>(
    value: &usize,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_u64(if *value == usize::MAX {
        u64::MAX
    } else {
        *value as u64
    })
}

fn deserialize_output_budget<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<usize, D::Error> {
    match u64::deserialize(deserializer)? {
        u64::MAX => Ok(usize::MAX),
        value => usize::try_from(value).map_err(serde::de::Error::custom),
    }
}

impl RemoteContext {
    #[must_use]
    pub fn new(session_id: String, call_id: String, turn_id: Option<String>) -> Self {
        Self {
            model: String::new(),
            session_id,
            root_session_id: None,
            call_id,
            turn_id,
            history: Arc::default(),
            output_token_budget: usize::try_from(9_007_199_254_740_991_u64).unwrap_or(usize::MAX),
            instruction_revision: None,
            host_context: None,
            tool_settings: ToolSettings::DEFAULT,
            deferred_output: false,
        }
    }

    pub fn from_context(context: ToolContext<'_>) -> Self {
        Self {
            model: context.model().into(),
            session_id: context.session_id().into(),
            root_session_id: Some(context.root_session_id().into()),
            call_id: context.call_id().into(),
            turn_id: context.turn_id().map(Into::into),
            history: crate::embedded::shared_history(context),
            output_token_budget: context.output_token_budget(),
            instruction_revision: context.instruction_revision(),
            host_context: context.host_context().map(Into::into),
            tool_settings: context.tool_settings(),
            deferred_output: context.deferred_output(),
        }
    }

    #[must_use]
    pub const fn with_tool_settings(mut self, tool_settings: ToolSettings) -> Self {
        self.tool_settings = tool_settings;
        self
    }

    pub fn owned(&self) -> OwnedToolContext {
        OwnedToolContext {
            instruction_revision: self.instruction_revision,
            model: self.model.clone(),
            session_id: self.session_id.clone(),
            root_session_id: self.root_session_id.clone(),
            call_id: self.call_id.clone(),
            turn_id: self.turn_id.as_deref().map(Arc::from),
            history: Arc::clone(&self.history),
            output_token_budget: self.output_token_budget,
            host_context: self.host_context.as_deref().map(Arc::from),
            tool_settings: self.tool_settings,
            cell_gate: None,
            deferred_output: self.deferred_output,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandEnvironment {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_repository: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_status: Option<String>,
}

const fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandList<T> {
    #[serde(default)]
    pub items: Vec<T>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub omitted: u64,
}

impl<T> Default for HandList<T> {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

impl<T> HandList<T> {
    #[must_use]
    pub const fn new(items: Vec<T>) -> Self {
        Self { items, omitted: 0 }
    }

    #[must_use]
    pub fn limited(mut self, limit: usize) -> Self {
        if self.items.len() > limit {
            self.omitted = self
                .omitted
                .saturating_add((self.items.len() - limit) as u64);
            self.items.truncate(limit);
        }
        self
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandProgram {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_line: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub command_line_omitted_bytes: u64,
}

impl HandProgram {
    #[must_use]
    pub fn limited(mut self, command_line_bytes: usize) -> Self {
        if let Some(line) = &mut self.command_line
            && line.len() > command_line_bytes
        {
            let end = line.floor_char_boundary(command_line_bytes);
            self.command_line_omitted_bytes = self
                .command_line_omitted_bytes
                .saturating_add((line.len() - end) as u64);
            line.truncate(end);
        }
        self
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandListener {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandTailscalePeer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub addresses: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub online: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandTailscale {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub addresses: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peers: Option<HandList<HandTailscalePeer>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandHostInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub architecture: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_cores: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_total_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_available_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub programs: Option<HandList<HandProgram>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listeners: Option<HandList<HandListener>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailscale: Option<HandTailscale>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostInfoLimits {
    pub items: usize,
    pub command_line_bytes: usize,
}

impl Default for HostInfoLimits {
    fn default() -> Self {
        Self {
            items: 500,
            command_line_bytes: 4096,
        }
    }
}

impl HandHostInfo {
    #[must_use]
    pub fn limited(mut self, limits: HostInfoLimits) -> Self {
        self.programs = self.programs.map(|p| {
            let mut p = p.limited(limits.items);
            p.items = p
                .items
                .into_iter()
                .map(|prog| prog.limited(limits.command_line_bytes))
                .collect();
            p
        });
        self.listeners = self.listeners.map(|l| l.limited(limits.items));
        if let Some(ts) = &mut self.tailscale {
            ts.peers = ts.peers.take().map(|p| p.limited(limits.items));
        }
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandPermission {
    Granted,
    Prompt,
    Denied,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandCapability {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<String>,
    pub permission: HandPermission,
}

pub const MOVE_CAPABILITY: &str = "move";

#[must_use]
pub fn move_capability() -> HandCapability {
    HandCapability {
        name: MOVE_CAPABILITY.to_owned(),
        description: "Moves to another brain by connecting before it disconnects".to_owned(),
        tools: Vec::new(),
        permission: HandPermission::Granted,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct HandDescription {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<HandEnvironment>,
    pub tools: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<HandCapability>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub tools_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip)]
    pub host: Option<HandHostInfo>,
}

#[derive(Serialize, Deserialize)]
pub enum RemoteOperation {
    Execute {
        source: String,
        context: RemoteContext,
        local_tools: Vec<ToolDefinition>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        local_tools_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hand: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selected_tools: Option<Vec<String>>,
    },
    Wait {
        input: String,
        context: RemoteContext,
    },
    Call {
        name: String,
        input: Value,
        context: RemoteContext,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selected_tools: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_time_ms: Option<u64>,
    },
    DetachTurn {
        session_id: String,
    },
    CancelTurn {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
    },
    Cancel {
        session_id: String,
    },
    CancelCall {
        session_id: String,
        call_id: String,
    },
    BeginTurn {
        session_id: String,
    },
    Preempt {
        session_id: String,
    },
    SettlePreempt {
        session_id: String,
    },
    EndTurn {
        session_id: String,
        turn_id: String,
        hook_event_name: String,
    },
    Notices {
        session_id: String,
        yield_time_ms: u64,
    },
    Capabilities,
    RequestCapability {
        name: String,
        reason: String,
    },
    HostInfo,
    Peer {
        operation: PeerOperation,
    },
}

fn unsaved(issue: String) -> CodeModeHostError {
    CodeModeHostError::unsent(format!(
        "the turn log was not saved: {issue}; the operation was not dispatched"
    ))
}

pub trait RemoteTransport: Send + Sync + 'static {
    fn supports_tool_selection(&self) -> bool {
        false
    }

    fn request<'a>(
        &'a self,
        operation: RemoteOperation,
        local_tools: Vec<Arc<dyn Tool>>,
        observer: Option<&'a mut dyn CodeModeObserver>,
    ) -> HostFuture<'a, Result<Option<CodeModeExecution>, CodeModeHostError>>;

    fn request_after<'a>(
        &'a self,
        operation: RemoteOperation,
        local_tools: Vec<Arc<dyn Tool>>,
        observer: Option<&'a mut dyn CodeModeObserver>,
        barrier: Arc<dyn RemoteBarrier>,
    ) -> HostFuture<'a, Result<Option<CodeModeExecution>, CodeModeHostError>> {
        Box::pin(async move {
            barrier.settle().await.map_err(unsaved)?;
            self.request(operation, local_tools, observer).await
        })
    }

    fn call(&self, operation: RemoteOperation) -> HostFuture<'_, Result<Value, CodeModeHostError>>;

    fn call_after(
        &self,
        operation: RemoteOperation,
        barrier: Arc<dyn RemoteBarrier>,
    ) -> HostFuture<'_, Result<Value, CodeModeHostError>> {
        Box::pin(async move {
            barrier.settle().await.map_err(unsaved)?;
            self.call(operation).await
        })
    }

    fn call_output(
        &self,
        operation: RemoteOperation,
        barrier: Option<Arc<dyn RemoteBarrier>>,
    ) -> HostFuture<'_, Result<ToolOutput, CodeModeHostError>> {
        Box::pin(async move {
            let value = match barrier {
                Some(barrier) => self.call_after(operation, barrier).await?,
                None => self.call(operation).await?,
            };
            output_from_wire(value)
        })
    }

    fn recover<'a>(
        &'a self,
        _context: &'a RemoteContext,
    ) -> Option<HostFuture<'a, Result<Option<Value>, CodeModeHostError>>> {
        None
    }

    fn adopt(&self, _context: &RemoteContext, _tools: Vec<Arc<dyn Tool>>) {}
    fn delivered(&self, _context: &RemoteContext, _execution: &CodeModeExecution) {}
    fn route_hands(&self, hands: Arc<dyn HandCalls>);
    fn notify(&self, operation: RemoteOperation) -> Result<(), CodeModeHostError>;
    fn detach_turn(
        &self,
        session_id: &str,
        observer: &mut (dyn FnMut(&str) -> Box<dyn CodeModeObserver> + Send),
    ) -> Result<(), CodeModeHostError>;
}

pub trait HandToolSelection: Send + Sync + 'static {
    fn allows(&self, session_id: &str, backend: &str, name: &str) -> bool;
}

pub struct RemoteCodeModeHost {
    transport: Arc<dyn RemoteTransport>,
    definitions: Vec<ToolDefinition>,
    hand: Atom<Option<String>>,
    selection: Option<Arc<dyn HandToolSelection>>,
    backends: Atom<HashMap<String, String>>,
    description: Option<HandDescription>,
    job_notices: bool,
    barrier: Option<Arc<dyn RemoteBarrier>>,
}

impl RemoteCodeModeHost {
    pub fn new(transport: impl RemoteTransport, definitions: Vec<ToolDefinition>) -> Self {
        Self {
            transport: Arc::new(transport),
            definitions,
            hand: Atom::default(),
            selection: None,
            backends: Atom::default(),
            description: None,
            job_notices: false,
            barrier: None,
        }
    }

    #[must_use]
    pub const fn job_notices(mut self, enabled: bool) -> Self {
        self.job_notices = enabled;
        self
    }

    #[must_use]
    pub fn barrier(mut self, barrier: Arc<dyn RemoteBarrier>) -> Self {
        self.barrier = Some(barrier);
        self
    }

    #[must_use]
    pub fn described(mut self, catalog: &RemoteCatalog) -> Self {
        self.job_notices = catalog.job_notices;
        self.description = Some(HandDescription {
            workspace: catalog.workspace.clone(),
            environment: catalog.environment.clone(),
            tools: catalog
                .definitions
                .iter()
                .map(|d| d.name().to_owned())
                .collect(),
            capabilities: catalog
                .capabilities
                .iter()
                .filter(|c| c.name != MOVE_CAPABILITY)
                .cloned()
                .collect(),
            tools_only: catalog.tools_only,
            version: catalog.version.clone(),
            host: catalog.host.clone(),
        });
        self
    }

    pub fn with_tool_selection(mut self, selection: Arc<dyn HandToolSelection>) -> Self {
        self.selection = Some(selection);
        self
    }

    pub fn recover_call<'a>(
        &'a self,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<Option<ToolOutput>, CodeModeHostError>> {
        Box::pin(async move {
            self.recovered(context)
                .await?
                .map(output_from_wire)
                .transpose()
        })
    }

    async fn recovered(
        &self,
        context: ToolContext<'_>,
    ) -> Result<Option<Value>, CodeModeHostError> {
        let context = RemoteContext::from_context(context);
        match self.transport.recover(&context) {
            Some(reply) => reply.await,
            None => Ok(None),
        }
    }

    fn selected_tools(&self, session_id: &str) -> Result<Option<Vec<String>>, CodeModeHostError> {
        let Some(selection) = &self.selection else {
            return Ok(None);
        };
        let backend = self
            .backends
            .read(|b| b.get(session_id).cloned())
            .ok_or_else(|| {
                CodeModeHostError::unsent(
                    "the session has no registered backend; nothing was dispatched",
                )
            })?;
        let selected: Vec<String> = self
            .definitions
            .iter()
            .filter(|d| selection.allows(session_id, &backend, d.name()))
            .map(|d| d.name().to_owned())
            .collect();
        if selected.len() == self.definitions.len() {
            return Ok(None);
        }
        if !self.transport.supports_tool_selection() {
            return Err(CodeModeHostError::unsent(
                "this hand does not support tool selection; nothing was dispatched",
            ));
        }
        Ok(Some(selected))
    }

    async fn run<'a>(
        &'a self,
        operation: RemoteOperation,
        tools: Vec<Arc<dyn Tool>>,
        observer: Option<&'a mut dyn CodeModeObserver>,
    ) -> Result<CodeModeExecution, CodeModeHostError> {
        match &self.barrier {
            Some(barrier) => {
                self.transport
                    .request_after(operation, tools, observer, Arc::clone(barrier))
                    .await?
            }
            None => self.transport.request(operation, tools, observer).await?,
        }
        .ok_or_else(|| CodeModeHostError::new("remote runner omitted execution result"))
    }

    fn request_unit<'a>(
        &'a self,
        operation: RemoteOperation,
        observer: Option<&'a mut dyn CodeModeObserver>,
    ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        Box::pin(async move {
            self.transport
                .request(operation, Vec::new(), observer)
                .await
                .map(|_| ())
        })
    }

    fn notify_logged(&self, operation: RemoteOperation, label: &str) {
        if let Err(error) = self.transport.notify(operation) {
            nanocode_trace::error!(%error, "remote {label} failed");
        }
    }

    async fn call_field<T: serde::de::DeserializeOwned>(
        &self,
        op: RemoteOperation,
        key: Option<&str>,
        label: &str,
    ) -> Result<T, CodeModeHostError> {
        let reply = self.transport.call(op).await?;
        let val = key.map_or(reply.clone(), |k| reply[k].clone());
        serde_json::from_value(val).map_err(|e| CodeModeHostError::new(format!("{label}: {e}")))
    }
}

impl CodeModeHost for RemoteCodeModeHost {
    fn tool_mode(&self) -> EmbeddedToolMode {
        EmbeddedToolMode::CodeOnly
    }
    fn carries_barrier(&self) -> bool {
        self.barrier.is_some()
    }
    fn describe(&self) -> Option<HandDescription> {
        self.description.clone()
    }
    fn runs_cells(&self) -> bool {
        !self.description.as_ref().is_some_and(|d| d.tools_only)
    }
    fn supports_cells(&self) -> bool {
        true
    }
    fn notices<'a>(
        &'a self,
        session_id: &'a str,
        wait: std::time::Duration,
    ) -> HostFuture<'a, Result<JobNotices, CodeModeHostError>> {
        Box::pin(async move {
            if !self.job_notices {
                return Ok(JobNotices::default());
            }
            self.call_field(
                RemoteOperation::Notices {
                    session_id: session_id.into(),
                    yield_time_ms: u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
                },
                None,
                "hand notices",
            )
            .await
        })
    }
    fn capabilities(&self) -> HostFuture<'_, Result<Vec<HandCapability>, CodeModeHostError>> {
        Box::pin(async move {
            if self
                .description
                .as_ref()
                .is_none_or(|d| d.capabilities.is_empty())
            {
                return Ok(Vec::new());
            }
            self.call_field(
                RemoteOperation::Capabilities,
                Some("capabilities"),
                "hand capabilities",
            )
            .await
        })
    }
    fn host_info(&self) -> HostFuture<'_, Result<Option<HandHostInfo>, CodeModeHostError>> {
        Box::pin(async move {
            if self.description.as_ref().is_none_or(|d| d.host.is_none()) {
                return Ok(None);
            }
            self.call_field(RemoteOperation::HostInfo, Some("host"), "hand host info")
                .await
                .map(Some)
        })
    }
    fn request_capability<'a>(
        &'a self,
        name: &'a str,
        reason: &'a str,
    ) -> HostFuture<'a, Result<HandPermission, CodeModeHostError>> {
        Box::pin(async move {
            if !self
                .description
                .as_ref()
                .is_some_and(|d| d.capabilities.iter().any(|c| c.name == name))
            {
                return Err(CodeModeHostError::new(format!(
                    "this hand offers no capability named `{name}`; nothing was requested"
                )));
            }
            self.call_field(
                RemoteOperation::RequestCapability {
                    name: name.to_owned(),
                    reason: reason.to_owned(),
                },
                Some("permission"),
                "hand permission",
            )
            .await
        })
    }
    fn peer(&self, operation: PeerOperation) -> HostFuture<'_, Result<Value, CodeModeHostError>> {
        Box::pin(async move {
            self.transport
                .call(RemoteOperation::Peer { operation })
                .await
        })
    }
    fn bind_session(&self, session_id: &str, backend: &str) {
        self.backends.update(|b| {
            b.insert(session_id.into(), backend.into());
        });
    }
    fn tool_definitions(&self, session_id: &str) -> Result<Vec<ToolDefinition>, CodeModeHostError> {
        let selected = self.selected_tools(session_id)?;
        Ok(self
            .definitions
            .iter()
            .filter(|d| {
                selected
                    .as_ref()
                    .is_none_or(|names| names.iter().any(|n| n == d.name()))
            })
            .cloned()
            .collect())
    }
    fn execute<'a>(
        &'a self,
        source: &'a str,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        self.execute_with_local_tools(source, context, Vec::new(), None)
    }
    fn execute_with_updates<'a>(
        &'a self,
        source: &'a str,
        context: ToolContext<'a>,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        self.execute_with_local_tools(source, context, Vec::new(), Some(observer))
    }
    fn execute_with_local_tools<'a>(
        &'a self,
        source: &'a str,
        context: ToolContext<'a>,
        tools: Vec<Arc<dyn Tool>>,
        observer: Option<&'a mut dyn CodeModeObserver>,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        Box::pin(async move {
            let selected_tools = self.selected_tools(context.session_id())?;
            if let Some(gate) = context.cell_gate() {
                gate.gate().await.map_err(CodeModeHostError::unsent)?;
            }
            let operation = RemoteOperation::Execute {
                source: source.into(),
                context: RemoteContext::from_context(context),
                local_tools: tools.iter().map(|t| t.definition()).collect(),
                local_tools_key: None,
                hand: Option::clone(&self.hand.get()),
                selected_tools,
            };
            self.run(operation, tools, observer).await
        })
    }
    fn wait_with_updates<'a>(
        &'a self,
        input: &'a str,
        context: ToolContext<'a>,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        Box::pin(async move {
            self.run(
                RemoteOperation::Wait {
                    input: input.into(),
                    context: RemoteContext::from_context(context),
                },
                Vec::new(),
                Some(observer),
            )
            .await
        })
    }
    fn call<'a>(
        &'a self,
        name: &'a str,
        input: Value,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<ToolOutput, CodeModeHostError>> {
        Box::pin(async move {
            let selected_tools = self.selected_tools(context.session_id())?;
            if selected_tools
                .as_ref()
                .is_some_and(|names| !names.iter().any(|allowed| allowed == name))
            {
                return Err(CodeModeHostError::unsent(format!(
                    "hand tool `{name}` is not permitted for this session; nothing was dispatched"
                )));
            }
            let operation = RemoteOperation::Call {
                name: name.into(),
                input,
                run_time_ms: context
                    .run_time()
                    .map(|rt| u64::try_from(rt.as_millis()).unwrap_or(u64::MAX)),
                context: RemoteContext::from_context(context),
                selected_tools,
            };
            self.transport
                .call_output(operation, self.barrier.clone())
                .await
        })
    }
    fn recover<'a>(
        &'a self,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<Option<CodeModeExecution>, CodeModeHostError>> {
        Box::pin(async move {
            let Some(mut value) = self.recovered(context).await? else {
                return Ok(None);
            };
            ReceivedCalls::default().execution(&mut value)?;
            let execution =
                serde_json::from_value(value).map_err(|e| CodeModeHostError::new(e.to_string()))?;
            self.transport
                .delivered(&RemoteContext::from_context(context), &execution);
            Ok(Some(execution))
        })
    }
    fn recover_call<'a>(
        &'a self,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<Option<ToolOutput>, CodeModeHostError>> {
        Self::recover_call(self, context)
    }
    fn adopt<'a>(
        &'a self,
        context: ToolContext<'a>,
        tools: Vec<Arc<dyn Tool>>,
    ) -> HostFuture<'a, ()> {
        Box::pin(async move {
            self.transport
                .adopt(&RemoteContext::from_context(context), tools);
        })
    }
    fn route_hands(&self, name: &str, hands: Arc<dyn HandCalls>) {
        struct Origin {
            here: Arc<str>,
            hands: Arc<dyn HandCalls>,
        }
        impl HandCalls for Origin {
            fn here(&self, hand: &str) -> bool {
                self.hands.here(hand)
            }
            fn auto(&self, tool: &str) -> bool {
                self.hands.auto(tool)
            }
            fn call<'a>(
                &'a self,
                hand: &'a str,
                name: &'a str,
                input: Value,
                context: ToolContext<'a>,
            ) -> HostFuture<'a, ToolOutput> {
                self.hands.call(hand, name, input, context)
            }
            fn recover<'a>(
                &'a self,
                hand: &'a str,
                context: ToolContext<'a>,
            ) -> HostFuture<'a, Option<ToolOutput>> {
                self.hands.recover(hand, context)
            }
            fn call_once<'a>(
                &'a self,
                hand: &'a str,
                name: &'a str,
                input: Value,
                context: ToolContext<'a>,
            ) -> HostFuture<'a, ToolOutput> {
                self.hands.call_once(hand, name, input, context)
            }
            fn copy<'a>(
                &'a self,
                from_hand: Option<&'a str>,
                from_path: &'a str,
                to_hand: Option<&'a str>,
                to_path: &'a str,
                context: ToolContext<'a>,
            ) -> HostFuture<'a, ToolOutput> {
                self.hands.copy(
                    from_hand.or(Some(self.here.as_ref())),
                    from_path,
                    to_hand.or(Some(self.here.as_ref())),
                    to_path,
                    context,
                )
            }
        }
        self.hand.set(Some(name.into()));
        self.transport.route_hands(Arc::new(Origin {
            here: Arc::from(name),
            hands,
        }));
    }
    fn begin_turn(&self, session_id: &str) {
        self.notify_logged(
            RemoteOperation::BeginTurn {
                session_id: session_id.into(),
            },
            "begin turn",
        );
    }
    fn settle_preempt(&self, session_id: &str) {
        self.notify_logged(
            RemoteOperation::SettlePreempt {
                session_id: session_id.into(),
            },
            "settle preempt",
        );
    }
    fn preempt_turn<'a>(
        &'a self,
        session_id: &'a str,
    ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        self.request_unit(
            RemoteOperation::Preempt {
                session_id: session_id.into(),
            },
            None,
        )
    }
    fn detach_turn(
        &self,
        session_id: &str,
        observer: &mut (dyn FnMut(&str) -> Box<dyn CodeModeObserver> + Send),
    ) {
        if let Err(error) = self.transport.detach_turn(session_id, observer) {
            nanocode_trace::error!(%error, "remote detach turn failed");
        }
    }
    fn cancel_turn<'a>(
        &'a self,
        session_id: &'a str,
    ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        self.request_unit(
            RemoteOperation::CancelTurn {
                session_id: session_id.into(),
                turn_id: None,
            },
            None,
        )
    }
    fn cancel_with_updates<'a>(
        &'a self,
        session_id: &'a str,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        self.request_unit(
            RemoteOperation::Cancel {
                session_id: session_id.into(),
            },
            Some(observer),
        )
    }
    fn cancel_turn_with_updates<'a>(
        &'a self,
        session_id: &'a str,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        self.request_unit(
            RemoteOperation::CancelTurn {
                session_id: session_id.into(),
                turn_id: None,
            },
            Some(observer),
        )
    }
    fn cancel<'a>(&'a self, session_id: &'a str) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        self.request_unit(
            RemoteOperation::Cancel {
                session_id: session_id.into(),
            },
            None,
        )
    }
}

fn serialize_catalog_definitions<S: serde::Serializer>(
    definitions: &[ToolDefinition],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(definitions.iter().map(CatalogDefinition))
}

struct CatalogDefinition<'a>(&'a ToolDefinition);

impl Serialize for CatalogDefinition<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut value = serde_json::to_value(self.0).map_err(serde::ser::Error::custom)?;
        attach_output_schemas(&mut value, self.0);
        value.serialize(serializer)
    }
}

fn attach_output_schemas(value: &mut Value, definition: &ToolDefinition) {
    match definition {
        ToolDefinition::Function {
            output_schema: Some(schema),
            ..
        } => {
            if let Value::Object(fields) = value {
                fields.insert("output_schema".into(), schema.as_value().clone());
            }
        }
        ToolDefinition::Namespace { tools, .. } => {
            if let Some(Value::Array(values)) = value.get_mut("tools") {
                for (value, tool) in values.iter_mut().zip(tools) {
                    attach_output_schemas(value, tool);
                }
            }
        }
        _ => {}
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RemoteFrame {
    Catalog {
        #[serde(serialize_with = "serialize_catalog_definitions")]
        definitions: Vec<ToolDefinition>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        runtime_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_frame_bytes: Option<usize>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        resumable: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        tool_selection: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cancels_calls: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        caches_local_tools: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        job_notices: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        environment: Option<HandEnvironment>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        capabilities: Vec<HandCapability>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        tools_only: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<HandHostInfo>,
    },
    Request {
        id: u64,
        operation: RemoteOperation,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_frame_bytes: Option<usize>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        resumable: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        extend_yield: bool,
    },
    Reply {
        id: u64,
        result: Result<Option<Value>, String>,
    },
    Update {
        id: u64,
        update: Value,
    },
    Callback {
        id: u64,
        name: String,
        input: Value,
        freeform: bool,
        context: RemoteContext,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hand: Option<String>,
    },
    CallbackCancel {
        id: u64,
    },
    DetachedUpdate {
        session_id: String,
        origin_call_id: String,
        update: Value,
    },
    DetachedComplete {
        session_id: String,
        origin_call_id: String,
    },
    CallbackResult {
        id: u64,
        result: Result<Value, String>,
    },
    Ack {
        ids: Vec<u64>,
    },
    Resume {
        pending: Vec<u64>,
    },
    Move,
}

impl RemoteFrame {
    #[must_use]
    pub const fn dispatches(&self) -> bool {
        matches!(
            self,
            Self::Request {
                operation: RemoteOperation::Execute { .. }
                    | RemoteOperation::Wait { .. }
                    | RemoteOperation::Call { .. },
                ..
            }
        )
    }

    pub fn encode(&self, max_frame_bytes: usize) -> Result<String, CodeModeHostError> {
        let text =
            serde_json::to_string(self).map_err(|e| CodeModeHostError::new(e.to_string()))?;
        if text.len() > max_frame_bytes {
            return Err(oversized(text.len(), max_frame_bytes));
        }
        Ok(text)
    }

    pub fn decode(text: &str, max_frame_bytes: usize) -> Result<Self, CodeModeHostError> {
        if text.len() > max_frame_bytes {
            return Err(CodeModeHostError::new(
                "remote frame exceeds caller max_frame_bytes policy",
            ));
        }
        serde_json::from_str(text).map_err(|e| CodeModeHostError::new(e.to_string()))
    }
}

#[must_use]
pub fn oversized(bytes: usize, max_frame_bytes: usize) -> CodeModeHostError {
    CodeModeHostError::new(format!(
        "remote frame of {bytes} bytes exceeds the connection's max_frame_bytes policy of {max_frame_bytes} bytes"
    ))
}

pub const NO_CATALOG: &str = "runner did not publish a code mode catalog";
pub const HAND_REPLACED: &str = "another hand attached under this name";
pub const HAND_RESTARTED: &str = "the hand reconnected as a new runtime, so it no longer has this connection's cells; dispatched operations have unknown outcomes and were not retried";
pub const NOT_RECEIVED: &str =
    "the hand never received this operation before its connection dropped; it was not dispatched";
pub const REQUEST_IN_USE: &str = "the hand is already running or retaining another operation under this request id; it was not dispatched";
pub const LOCAL_TOOLS_UNKNOWN: &str = "the hand holds no brain tool definitions under this key on this connection; it was not dispatched";

#[must_use]
pub fn local_tools_key(definitions: &[ToolDefinition]) -> Option<String> {
    let encoded = serde_json::to_vec(definitions).ok()?;
    Some(nanocode_digest::blake3(&encoded).to_hex().to_string())
}

#[derive(PartialEq, Deserialize)]
pub struct RemoteCatalog {
    pub definitions: Vec<ToolDefinition>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub runtime_id: Option<String>,
    #[serde(default)]
    pub max_frame_bytes: Option<usize>,
    #[serde(default)]
    pub resumable: bool,
    #[serde(default)]
    pub tool_selection: bool,
    #[serde(default)]
    pub cancels_calls: bool,
    #[serde(default)]
    pub caches_local_tools: bool,
    #[serde(default)]
    pub job_notices: bool,
    #[serde(default)]
    pub environment: Option<HandEnvironment>,
    #[serde(default)]
    pub capabilities: Vec<HandCapability>,
    #[serde(default)]
    pub tools_only: bool,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub host: Option<HandHostInfo>,
}

impl RemoteCatalog {
    pub fn decode(text: &str, max_frame_bytes: usize) -> Result<Self, CodeModeHostError> {
        Self::try_from(RemoteFrame::decode(text, max_frame_bytes)?)
    }

    #[must_use]
    pub fn resumes(&self) -> Option<&str> {
        self.runtime_id.as_deref().filter(|_| self.resumable)
    }

    #[must_use]
    pub fn publishes(&self, name: &str) -> bool {
        self.definitions.iter().any(|d| d.name() == name)
    }

    #[must_use]
    pub fn frame_limit(&self, limit: usize) -> usize {
        self.max_frame_bytes.map_or(limit, |b| b.min(limit))
    }
}

impl From<RemoteCatalog> for RemoteFrame {
    fn from(c: RemoteCatalog) -> Self {
        Self::Catalog {
            definitions: c.definitions,
            name: c.name,
            workspace: c.workspace,
            runtime_id: c.runtime_id,
            max_frame_bytes: c.max_frame_bytes,
            resumable: c.resumable,
            tool_selection: c.tool_selection,
            cancels_calls: c.cancels_calls,
            caches_local_tools: c.caches_local_tools,
            job_notices: c.job_notices,
            environment: c.environment,
            capabilities: c.capabilities,
            tools_only: c.tools_only,
            version: c.version,
            host: c.host,
        }
    }
}

impl TryFrom<RemoteFrame> for RemoteCatalog {
    type Error = CodeModeHostError;

    fn try_from(frame: RemoteFrame) -> Result<Self, Self::Error> {
        match frame {
            RemoteFrame::Catalog {
                definitions,
                name,
                workspace,
                runtime_id,
                max_frame_bytes,
                resumable,
                tool_selection,
                cancels_calls,
                caches_local_tools,
                job_notices,
                environment,
                capabilities,
                tools_only,
                version,
                host,
            } => Ok(Self {
                definitions,
                name,
                workspace,
                runtime_id,
                max_frame_bytes,
                resumable,
                tool_selection,
                cancels_calls,
                caches_local_tools,
                job_notices,
                environment,
                capabilities,
                tools_only,
                version,
                host,
            }),
            _ => Err(CodeModeHostError::new(NO_CATALOG)),
        }
    }
}

pub fn nested(call: &NestedToolCall) -> Value {
    serde_json::to_value(call).expect("NestedToolCall serializes")
}

pub fn execution_to_wire(value: CodeModeExecution) -> Value {
    serde_json::to_value(value).expect("CodeModeExecution serializes")
}

pub fn deliver_update(
    observer: &mut dyn CodeModeObserver,
    value: Value,
) -> Result<(), CodeModeHostError> {
    if value.get("await_ms").is_some() {
        return Ok(());
    }
    if let Some(call) = value.get("completed") {
        let call: NestedToolCall = serde_json::from_value(call.clone())
            .map_err(|e| CodeModeHostError::new(e.to_string()))?;
        observer.update(CodeModeUpdate::NestedCallCompleted(&call));
    } else if let Some(notification) = value.get("notification") {
        let n: CodeModeNotification = serde_json::from_value(notification.clone())
            .map_err(|e| CodeModeHostError::new(e.to_string()))?;
        observer.update(CodeModeUpdate::Notification(&n));
    } else {
        let call_id = value["call_id"]
            .as_str()
            .ok_or_else(|| CodeModeHostError::new("missing update call_id"))?;
        let name = value["name"]
            .as_str()
            .ok_or_else(|| CodeModeHostError::new("missing update name"))?;
        observer.update(CodeModeUpdate::NestedCallStarted {
            call_id,
            name,
            input: &value["input"],
        });
    }
    Ok(())
}
