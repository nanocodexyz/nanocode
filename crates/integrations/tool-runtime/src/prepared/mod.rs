use std::{
    collections::HashSet,
    fmt,
    panic::AssertUnwindSafe,
    sync::Arc,
    time::{Duration, Instant},
};

use nanocode_sync::FutureExt;
use nanocode_tools::ToolOutputWire;
use nanocode_trace::{Instrument, Level, Span, enabled, event, info_span, warn};
use serde_json::{Value, json, value::to_raw_value};

use crate::{Tool, ToolContext, ToolDefinition, ToolInput, ToolOutput, Tools};

const DEFAULT_TIMEOUT_MS: u64 = 9_007_199_254_740_991;
const MCP_DISCOVERY_TIMEOUT: Duration = Duration::from_millis(120_000);

enum Handler {
    Fixed(Arc<dyn Tool>),
    Mcp(crate::mcp::PreparedMcpTool),
}

struct Entry {
    provider: Box<str>,
    remote_name: Box<str>,
    definition: ToolDefinition,
    parallel_safe: bool,
    timeout_ms: u64,
    routing: Option<nanocode_tool_host::WorkspaceToolRouting>,
    handler: Handler,
}

impl Entry {
    fn fixed(
        provider: &'static str,
        def: ToolDefinition,
        parallel_safe: bool,
        timeout_ms: u64,
        tool: Arc<dyn Tool>,
    ) -> Self {
        Self {
            provider: provider.into(),
            remote_name: def.name().into(),
            definition: def,
            parallel_safe,
            timeout_ms,
            routing: None,
            handler: Handler::Fixed(tool),
        }
    }
    fn mcp(tool: crate::mcp::PreparedMcpTool) -> Self {
        Self {
            provider: tool.provider().into(),
            remote_name: tool.remote_name().into(),
            definition: tool.definition().clone(),
            parallel_safe: tool.supports_parallel_tool_calls(),
            timeout_ms: u64::try_from(tool.timeout().as_millis()).unwrap_or(u64::MAX),
            routing: None,
            handler: Handler::Mcp(tool),
        }
    }
}

pub(crate) struct PreparedTools {
    entries: Vec<Entry>,
    mcps: Vec<Arc<crate::mcp::Mcp>>,
    workspaces: Vec<Arc<dyn crate::workspace_runtime::WorkspaceExecutor>>,
}

impl PreparedTools {
    pub(crate) fn prepare(tools: &Tools) -> Result<Self, PreparedToolError> {
        let non_attachable = |m: &str| {
            Err(PreparedToolError::other(format!(
                "tool selection is not attachable: {m}"
            )))
        };
        if tools.workspace_enabled() && tools.workspace_source().is_none() {
            return non_attachable(
                "enabled workspace tools require a pinned WorkspaceTools source",
            );
        }
        if tools.web_search_enabled() {
            return non_attachable(
                "built-in web search has no attached executor; disable it for this placement",
            );
        }
        if tools.image_generation_enabled() {
            return non_attachable(
                "built-in image generation has no attached executor; disable it for this placement",
            );
        }
        if tools.has_unattachable_provider() {
            return non_attachable(
                "a generic dynamic provider cannot produce an immutable catalog; add MCP with ToolsBuilder::add",
            );
        }
        let mut entries: Vec<Entry> = tools
            .registered_tools()
            .map(|t| {
                let def = t.definition();
                validate_def(&def)?;
                Ok(Entry::fixed(
                    "fixed",
                    def,
                    t.supports_parallel_tool_calls(),
                    DEFAULT_TIMEOUT_MS,
                    Arc::clone(t),
                ))
            })
            .collect::<Result<_, PreparedToolError>>()?;
        let mut workspaces = Vec::new();
        if tools.workspace_enabled()
            && let Some(src) = tools.workspace_source()
        {
            let ws = src.create(tools.process_environment().as_ref().clone(), None);
            for t in ws.tools() {
                let def = t.definition();
                validate_def(&def)?;
                let timeout = ws.timeout_ms(def.name()).unwrap_or(DEFAULT_TIMEOUT_MS);
                let parallel = t.supports_parallel_tool_calls();
                entries.push(Entry::fixed("workspace", def, parallel, timeout, t));
            }
            workspaces.push(ws);
        }
        let mut names = HashSet::with_capacity(entries.len());
        let policies = tools.code_mode_policies();
        for e in &mut entries {
            if !names.insert(e.definition.name()) {
                return Err(PreparedToolError::duplicate(e.definition.name()));
            }
            e.routing = policies
                .iter()
                .find_map(|p| p.workspace_routing(&e.remote_name));
        }
        let mcps = tools
            .attachable_providers()
            .iter()
            .map(|p| {
                Arc::clone(p).downcast::<crate::mcp::Mcp>().map_err(|_| {
                    PreparedToolError::other("tool selection is not attachable: an attachable provider is not an MCP catalog")
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            entries,
            mcps,
            workspaces,
        })
    }
}

pub(crate) struct PreparedToolCall {
    pub(crate) model: String,
    pub(crate) session_id: String,
    pub(crate) turn_id: Option<String>,
    pub(crate) call_id: String,
    pub(crate) name: String,
    pub(crate) input: Value,
    pub(crate) output_token_budget: usize,
}

pub(crate) struct PreparedToolRuntime {
    entries: Vec<Entry>,
    workspaces: Vec<Arc<dyn crate::workspace_runtime::WorkspaceExecutor>>,
}

impl PreparedToolRuntime {
    pub(crate) async fn initialize(tools: PreparedTools) -> Result<Self, PreparedToolError> {
        let PreparedTools {
            mut entries,
            mcps,
            workspaces,
        } = tools;
        for mcp in mcps {
            let found = mcp
                .prepared_snapshot(MCP_DISCOVERY_TIMEOUT)
                .await
                .map_err(|v| {
                    PreparedToolError::other(format!("failed to initialize attached MCP: {v}"))
                })?;
            entries.extend(found.into_iter().map(Entry::mcp));
        }
        entries.sort_by(|a, b| a.definition.name().cmp(b.definition.name()));
        if let Some(p) = entries
            .windows(2)
            .find(|p| p[0].definition.name() == p[1].definition.name())
        {
            return Err(PreparedToolError::duplicate(p[0].definition.name()));
        }
        Ok(Self {
            entries,
            workspaces,
        })
    }

    pub(crate) async fn end_turn(&self, session_id: &str, turn_id: &str, hook: &str) {
        for e in &self.entries {
            if let Handler::Fixed(tool) = &e.handler
                && let Err(error) = tool.end_turn(session_id, turn_id, hook).await
            {
                warn!(target: "nanocode_code_mode::attachment", %error, "attached tool turn cleanup failed; not retried");
            }
        }
    }

    pub(crate) fn timeout_ms(&self, name: &str) -> Option<u64> {
        self.entries
            .iter()
            .find(|e| e.definition.name() == name)
            .map(|e| e.timeout_ms)
    }

    pub(crate) fn catalog(&self) -> Result<Value, PreparedToolError> {
        Ok(Value::Array(
            self.entries
                .iter()
                .map(catalog_entry)
                .collect::<Result<_, _>>()?,
        ))
    }

    pub(crate) async fn execute(
        &self,
        call: PreparedToolCall,
    ) -> Result<ToolOutputWire, PreparedToolError> {
        let entry = self
            .entries
            .iter()
            .find(|e| e.definition.name() == call.name)
            .ok_or_else(|| {
                PreparedToolError::other(format!("unknown attached tool `{}`", call.name))
            })?;
        let trace_on = enabled!(target: "nanocode_code_mode", Level::INFO);
        let input_content = trace_on
            .then(|| serde_json::to_string(&call.input))
            .transpose()
            .map_err(PreparedToolError::InvalidOutput)?;
        let ctx = ToolContext::new(
            &call.model,
            &call.session_id,
            &call.call_id,
            &[],
            call.output_token_budget,
        )
        .with_turn_id(call.turn_id.as_deref());
        let span = info_span!(
            target: "nanocode_code_mode", "attached_tool.execute",
            tool.name = call.name, session.id = call.session_id, tool.call_id = call.call_id,
            status = nanocode_trace::field::Empty, duration_ns = nanocode_trace::field::Empty,
        );
        let started = Instant::now();
        let output = match &entry.handler {
            Handler::Mcp(tool) => {
                if !call.input.is_object() {
                    return Err(PreparedToolError::invalid_input(&call.name, "an object"));
                }
                trace_content(&span, "tool.arguments", input_content.as_deref());
                run_guarded(&span, tool.execute(call.input, ctx)).await
            }
            Handler::Fixed(tool) => {
                let input = input_for_def(&entry.definition, call.input)?;
                trace_content(&span, "tool.arguments", input_content.as_deref());
                run_guarded(&span, async {
                    tool.execute(input, ctx)
                        .await
                        .unwrap_or_else(|e| ToolOutput::error(e.to_string()))
                })
                .await
            }
        };
        let wire = output
            .into_wire()
            .map_err(PreparedToolError::InvalidOutput)?;
        span.record("status", if wire.success { "completed" } else { "failed" });
        span.record(
            "duration_ns",
            u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
        );
        if trace_on {
            let content = serde_json::to_string(&wire).map_err(PreparedToolError::InvalidOutput)?;
            trace_content(&span, "tool.output", Some(&content));
        }
        Ok(wire)
    }

    pub(crate) async fn shutdown(&self) {
        for ws in &self.workspaces {
            ws.cancel().await;
        }
    }
}

fn trace_content(span: &Span, name: &'static str, content: Option<&str>) {
    if let Some(content) = content {
        event!(target: "nanocode_code_mode", parent: span, Level::INFO, name, content = %content, "tool content");
    }
}

async fn run_guarded(
    span: &Span,
    fut: impl std::future::Future<Output = ToolOutput>,
) -> ToolOutput {
    match AssertUnwindSafe(fut.instrument(span.clone()))
        .catch_unwind()
        .await
    {
        Ok(output) => output,
        Err(payload) => {
            trace_content(
                span,
                "tool.panic",
                Some(&nanocode_tool_host::panic_message(payload)),
            );
            ToolOutput::error("aborted")
        }
    }
}

fn validate_def(def: &ToolDefinition) -> Result<(), PreparedToolError> {
    match def {
        ToolDefinition::Function { .. } => Ok(()),
        ToolDefinition::Custom { format, .. } if &*format.kind == "grammar" => Ok(()),
        ToolDefinition::Custom { name, .. } | ToolDefinition::Namespace { name, .. } => {
            Err(PreparedToolError::unsupported(name))
        }
        ToolDefinition::ToolSearch { .. } => Err(PreparedToolError::unsupported("tool_search")),
        ToolDefinition::WebSearch { .. } => Err(PreparedToolError::unsupported("web_search")),
    }
}

fn catalog_entry(e: &Entry) -> Result<Value, PreparedToolError> {
    let def = match &e.definition {
        ToolDefinition::Function {
            name,
            description,
            strict,
            parameters,
            output_schema,
            ..
        } => {
            let mut obj = json!({"type": "function", "name": name, "description": description, "strict": strict, "parameters": parameters.as_value()});
            if let Some(s) = output_schema {
                obj["output_schema"] = s.as_value().clone();
            }
            obj
        }
        ToolDefinition::Custom {
            name,
            description,
            format,
            ..
        } => json!({
            "type": "custom", "name": name, "description": description,
            "format": {"type": "grammar", "syntax": format.syntax, "definition": format.definition},
        }),
        def => return Err(PreparedToolError::unsupported(def.name())),
    };
    let mut item = json!({
        "provider": e.provider, "remote_name": e.remote_name, "definition": def,
        "parallel_safe": e.parallel_safe, "timeout_ms": e.timeout_ms,
    });
    if let Some(r) = e.routing {
        item["routing"] = json!(r.as_str());
    }
    Ok(item)
}

fn input_for_def(def: &ToolDefinition, input: Value) -> Result<ToolInput, PreparedToolError> {
    match def {
        ToolDefinition::Function { name, .. } if !input.is_object() => {
            Err(PreparedToolError::invalid_input(name, "an object"))
        }
        ToolDefinition::Function { .. } => to_raw_value(&input)
            .map(ToolInput::Function)
            .map_err(PreparedToolError::InvalidOutput),
        ToolDefinition::Custom { name, .. } => input
            .as_str()
            .map(|s| ToolInput::Freeform(s.to_owned()))
            .ok_or_else(|| PreparedToolError::invalid_input(name, "a string")),
        def => Err(PreparedToolError::unsupported(def.name())),
    }
}

#[derive(Debug)]
pub(crate) enum PreparedToolError {
    Other(String),
    InvalidOutput(serde_json::Error),
}

impl PreparedToolError {
    fn other(msg: impl Into<String>) -> Self {
        Self::Other(msg.into())
    }
    fn duplicate(name: &str) -> Self {
        Self::Other(format!(
            "attached tool name `{name}` is present more than once after discovery"
        ))
    }
    fn invalid_input(name: &str, expected: &str) -> Self {
        Self::Other(format!("attached tool `{name}` requires {expected} input"))
    }
    fn unsupported(name: &str) -> Self {
        Self::Other(format!(
            "attached tool `{name}` has a non-executable definition"
        ))
    }
}

impl fmt::Display for PreparedToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Other(v) => f.write_str(v),
            Self::InvalidOutput(v) => write!(f, "failed to encode attached tool output: {v}"),
        }
    }
}

impl std::error::Error for PreparedToolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidOutput(v) => Some(v),
            Self::Other(_) => None,
        }
    }
}
