use std::{borrow::Cow, collections::HashSet, path::PathBuf, sync::Arc, time::Duration};

pub use nanocode_code_mode::embedded::*;
use nanocode_sync::Swap;
use nanocode_tool_contracts::ToolSettings;
use nanocode_tools::{Tool, ToolContext, ToolDefinition, ToolInput, ToolOutput};
use nanocode_types::responses::CustomToolFormat;

use crate::{
    CodeModeToolPolicy, TextPins, ToolExposure, ToolRecovery, Tools,
    code_mode_description::ExecLayout,
    effects::EffectGate,
    wrap::{
        IgnoreUpdates, finalize_resumable_specs, hand_input, order_model_specs,
        sort_direct_definitions, stamp_context,
    },
};

const EXEC_GRAMMAR: &str = r"start: /[\s\S]+/";
const EXEC_DESCRIPTION: &str = r"Run JavaScript in the embedded host.
- `tools` contains the application-defined async tools listed below.
- `ALL_TOOLS` lists the callable nested tools for this execution. Separately exposed host tools may require direct invocation; do not assume they have a `tools` binding.
- `text(value)` and `image(value)` append output for the model.
- `generatedImage(result)` appends an image-generation result for the model.
- `store(key, value)` and `load(key)` retain serializable values across calls.
- JavaScript runs inside the Node or browser host supplied by the embedding application.";
const DEFERRED_TOOLS_DESCRIPTION: &str = r"Some deferred nested tools are omitted from this description. They remain available on the global `tools` object and are listed in `ALL_TOOLS`. Use `tool_search` to discover remote tools before calling them.";

pub fn bind_host(tools: Tools, host: impl CodeModeHost) -> Tools {
    tools.code_mode_host(host)
}

pub struct EmbeddedToolRuntime {
    working_directory: Arc<str>,
    host: Option<Arc<dyn CodeModeHost>>,
    session_id: Option<Arc<str>>,
    local: Vec<LocalTool>,
    callable_tool_names: Swap<HashSet<String>>,
    policies: Vec<Arc<dyn CodeModeToolPolicy>>,
    recovery: Option<Arc<dyn ToolRecovery>>,
    effect_gate: Option<Arc<dyn EffectGate>>,
    brief: Arc<[String]>,
    full: Option<Arc<[String]>>,
    also_direct: Arc<[String]>,
    layout: ExecLayout,
    text_pins: Option<Arc<dyn TextPins>>,
    cell_yield: Option<Duration>,
    exec_yield: Option<Duration>,
    output_budget: Option<usize>,
    full_exec_description: bool,
    direct: bool,
    prefer_direct: bool,
    tool_settings: ToolSettings,
    web_search: bool,
}

struct LocalTool {
    name: Arc<str>,
    handler: Arc<dyn Tool>,
    model_visible: bool,
}

#[derive(Clone, Default)]
pub struct EmbeddedToolRuntimeControl {
    host: Option<Arc<dyn CodeModeHost>>,
    session_id: Option<Arc<str>>,
}

fn hosted(host: Option<&Arc<dyn CodeModeHost>>) -> Option<&Arc<dyn CodeModeHost>> {
    host.filter(|_| crate::selection::code_mode_hosts())
}

fn is_deferred(definition: &ToolDefinition) -> bool {
    matches!(
        definition,
        ToolDefinition::Function {
            defer_loading: Some(true),
            ..
        } | ToolDefinition::Custom {
            defer_loading: Some(true),
            ..
        }
    )
}

impl EmbeddedToolRuntime {
    fn host(&self) -> Option<&Arc<dyn CodeModeHost>> {
        hosted(self.host.as_ref())
    }

    fn tool_mode(&self) -> EmbeddedToolMode {
        match self.host() {
            Some(host) if !self.direct => host.tool_mode(),
            _ => EmbeddedToolMode::Direct,
        }
    }

    fn visible_local_definitions(&self) -> impl Iterator<Item = ToolDefinition> + '_ {
        self.local
            .iter()
            .filter(|tool| tool.model_visible)
            .map(|tool| tool.handler.definition())
    }

    pub fn new(workspace: impl Into<PathBuf>, builtin_tools: Vec<Arc<dyn Tool>>) -> Self {
        let workspace = workspace.into();
        Self {
            working_directory: Arc::from(workspace.to_string_lossy().into_owned()),
            host: None,
            session_id: None,
            local: builtin_tools
                .into_iter()
                .map(|handler| LocalTool {
                    name: Arc::from(handler.definition().name()),
                    handler,
                    model_visible: true,
                })
                .collect(),
            callable_tool_names: Swap::default(),
            policies: Vec::new(),
            recovery: None,
            effect_gate: None,
            brief: Arc::from([]),
            full: None,
            also_direct: Arc::from([]),
            layout: ExecLayout::default(),
            text_pins: None,
            cell_yield: None,
            exec_yield: None,
            output_budget: None,
            full_exec_description: true,
            direct: false,
            prefer_direct: false,
            tool_settings: ToolSettings::DEFAULT,
            web_search: false,
        }
    }

    #[must_use]
    pub const fn web_search_enabled(&self) -> bool {
        self.web_search
    }

    #[must_use]
    pub fn new_with_tools(
        workspace: impl Into<PathBuf>,
        builtin_tools: Vec<Arc<dyn Tool>>,
        tools: &Tools,
    ) -> Self {
        let mut runtime = Self::new(workspace, builtin_tools);
        runtime.host.clone_from(&tools.config.embedded_host);
        runtime
            .session_id
            .clone_from(&tools.config.embedded_session_id);
        runtime.policies = tools.code_mode_policies();
        runtime.recovery = tools.recovery();
        runtime.effect_gate = tools.effect_gate();
        runtime.brief = Arc::clone(&tools.config.brief_code_tools);
        runtime.full.clone_from(&tools.config.full_code_tools);
        runtime.also_direct = Arc::clone(&tools.config.direct_code_tools);
        runtime.layout.clone_from(&tools.config.code_tools_layout);
        runtime.text_pins.clone_from(&tools.config.text_pins);
        runtime.cell_yield = tools.config.cell_yield;
        runtime.exec_yield = tools.exec_yield();
        runtime.output_budget = tools.output_budget();
        runtime.full_exec_description = tools.full_exec_description;
        runtime.direct = tools.exposure() == ToolExposure::DirectOnly;
        runtime.prefer_direct = tools.prefers_direct();
        runtime.tool_settings = tools.tool_settings();
        runtime.web_search = tools.web_search_enabled();
        runtime
            .local
            .extend(tools.registered.iter().map(|registered| LocalTool {
                name: Arc::from(registered.handler.definition().name()),
                handler: Arc::clone(&registered.handler),
                model_visible: registered.exposure.unwrap_or_else(|| tools.exposure())
                    != ToolExposure::Hidden,
            }));
        if let Some(holds) = tools.holds() {
            for tool in &mut runtime.local {
                tool.handler = holds.wrap(Arc::clone(&tool.handler));
            }
        }
        runtime
    }

    #[must_use]
    pub fn carries_barrier(&self) -> bool {
        self.host().is_some_and(|host| host.carries_barrier())
    }

    #[must_use]
    pub const fn default_shell_name(&self) -> &'static str {
        "javascript"
    }

    #[must_use]
    pub fn working_directory(&self) -> &str {
        &self.working_directory
    }

    #[must_use]
    pub fn context_shell(&self) -> Arc<str> {
        self.host()
            .zip(self.session_id.as_deref())
            .and_then(|(host, session_id)| host.shell(session_id))
            .map_or_else(|| Arc::from(self.default_shell_name()), Arc::from)
    }

    #[must_use]
    pub fn context_directory(&self) -> Arc<str> {
        self.host()
            .zip(self.session_id.as_deref())
            .and_then(|(host, session_id)| host.working_directory(session_id))
            .map_or_else(|| Arc::clone(&self.working_directory), Arc::from)
    }

    #[must_use]
    pub fn control(&self) -> EmbeddedToolRuntimeControl {
        EmbeddedToolRuntimeControl {
            host: self.host().cloned(),
            session_id: self.session_id.clone(),
        }
    }

    #[must_use]
    pub fn model_specs(&self, session_id: &str) -> Vec<ToolDefinition> {
        self.model_contract(session_id).0
    }

    pub fn try_model_specs(&self, session_id: &str) -> Result<Vec<ToolDefinition>, String> {
        self.try_model_contract(session_id)
            .map(|(definitions, _)| definitions)
    }

    pub(crate) fn model_contract(
        &self,
        session_id: &str,
    ) -> (Vec<ToolDefinition>, Vec<(String, String)>) {
        let definitions =
            self.host()
                .map_or_else(Vec::new, |host| match host.tool_definitions(session_id) {
                    Ok(definitions) => definitions,
                    Err(error) => {
                        nanocode_trace::warn!(
                            target: "nanocode_code_mode",
                            %error,
                            "embedded Code Mode tool discovery failed"
                        );
                        Vec::new()
                    }
                });
        self.assemble_model_contract(definitions)
    }

    pub(crate) fn try_model_contract(
        &self,
        session_id: &str,
    ) -> Result<(Vec<ToolDefinition>, Vec<(String, String)>), String> {
        let definitions = match self.host() {
            Some(host) => host
                .tool_definitions(session_id)
                .map_err(|error| error.to_string())?,
            None => Vec::new(),
        };
        let (specs, nested) = self.assemble_model_contract(definitions);
        if self.tool_mode() == EmbeddedToolMode::Direct
            && specs.is_empty()
            && self
                .host()
                .is_some_and(|host| host.requires_hand(session_id))
        {
            return Err(
                "hand selected for this session exposes no callable tools; nothing was dispatched"
                    .to_owned(),
            );
        }
        Ok((specs, nested))
    }

    fn assemble_model_contract(
        &self,
        mut definitions: Vec<ToolDefinition>,
    ) -> (Vec<ToolDefinition>, Vec<(String, String)>) {
        let mode = self.tool_mode();
        definitions.retain(|definition| {
            !self.hidden_host_tool(definition.name())
                && !self
                    .local
                    .iter()
                    .any(|tool| tool.name.as_ref() == definition.name())
        });
        crate::code_mode_order::sort_definitions(&mut definitions);
        self.callable_tool_names.store(Arc::new(
            definitions
                .iter()
                .map(|definition| definition.name().to_owned())
                .collect(),
        ));
        if mode == EmbeddedToolMode::Direct {
            definitions.extend(self.visible_local_definitions());
            return (sort_direct_definitions(definitions), Vec::new());
        }
        if mode == EmbeddedToolMode::CodeOnly {
            definitions = definitions
                .into_iter()
                .map(|definition| match definition {
                    ToolDefinition::ToolSearch {
                        description,
                        parameters,
                        ..
                    } => ToolDefinition::function(
                        "tool_search",
                        format!("{description} Invoke tools.tool_search inside exec; discovered tools become callable in the next exec cell."),
                        parameters,
                    ),
                    definition => definition,
                })
                .collect();
            definitions.extend(self.visible_local_definitions());
            crate::code_mode_order::sort_definitions(&mut definitions);
        }
        let has_deferred_tools = definitions.iter().any(|definition| {
            matches!(definition, ToolDefinition::ToolSearch { .. }) || is_deferred(definition)
        });
        let (mut direct_definitions, code_mode_definitions): (Vec<_>, Vec<_>) =
            definitions.into_iter().partition(|definition| {
                mode != EmbeddedToolMode::CodeOnly
                    && (matches!(definition, ToolDefinition::ToolSearch { .. })
                        || self
                            .policies
                            .iter()
                            .any(|policy| policy.direct_host_tool(definition.name())))
            });
        if mode != EmbeddedToolMode::CodeOnly {
            direct_definitions.extend(
                code_mode_definitions
                    .iter()
                    .filter(|definition| {
                        self.also_direct
                            .iter()
                            .any(|name| name == definition.name())
                    })
                    .cloned(),
            );
        }
        let code_mode_definitions: Vec<_> = code_mode_definitions
            .into_iter()
            .map(|definition| crate::policy::code_mode_definition(&self.policies, definition))
            .collect();
        let prefer_direct = self.prefer_direct && mode != EmbeddedToolMode::CodeOnly;
        if !prefer_direct {
            direct_definitions = direct_definitions
                .into_iter()
                .map(|definition| {
                    crate::policy::augment_direct_definition(&self.policies, definition)
                })
                .collect();
        }
        if mode != EmbeddedToolMode::CodeOnly {
            direct_definitions.extend(self.visible_local_definitions());
        }
        let direct_definitions = sort_direct_definitions(direct_definitions);
        let code_mode_tool_names: Vec<_> = code_mode_definitions
            .iter()
            .map(|definition| {
                (
                    crate::code_mode_description::normalize_identifier(definition.name()),
                    definition.name().to_owned(),
                )
            })
            .collect();
        if prefer_direct && code_mode_definitions.is_empty() && !has_deferred_tools {
            return (direct_definitions, code_mode_tool_names);
        }
        let model_definitions = if self.host().is_some_and(|host| host.supports_cells()) {
            self.resumable_specs(
                code_mode_definitions,
                has_deferred_tools,
                mode == EmbeddedToolMode::CodeOnly,
                prefer_direct,
            )
        } else {
            self.single_shot_specs(
                code_mode_definitions,
                &code_mode_tool_names,
                has_deferred_tools,
                mode == EmbeddedToolMode::CodeOnly,
                prefer_direct,
            )
        };
        (
            order_model_specs(direct_definitions, model_definitions, prefer_direct),
            code_mode_tool_names,
        )
    }

    fn resumable_specs(
        &self,
        code_mode_definitions: Vec<ToolDefinition>,
        has_deferred_tools: bool,
        code_only: bool,
        prefer_direct: bool,
    ) -> Vec<ToolDefinition> {
        let (deferred, visible): (Vec<_>, Vec<_>) = code_mode_definitions
            .into_iter()
            .filter(|definition| !is_deferred(definition))
            .partition(|definition| definition.name().starts_with("mcp__"));
        let (brief, visible): (Vec<_>, Vec<_>) =
            visible
                .into_iter()
                .partition(|definition| match &self.full {
                    Some(full) => !full.iter().any(|name| name == definition.name()),
                    None => self.brief.iter().any(|name| name == definition.name()),
                });
        let summaries: Vec<_> = brief.iter().map(summary).collect();
        let has_deferred = has_deferred_tools || !deferred.is_empty();
        let compact = !self.full_exec_description;
        let mut exec = if prefer_direct {
            crate::code_mode_spec::exec_spec_for_fallback(
                &visible,
                &summaries,
                has_deferred,
                compact,
                &self.layout,
            )
        } else {
            crate::code_mode_spec::exec_spec_with(
                &visible,
                &summaries,
                has_deferred,
                true,
                compact,
                &self.layout,
            )
        };
        if let ToolDefinition::Custom { description, .. } = &mut exec {
            if !deferred.is_empty() {
                let names = deferred
                    .iter()
                    .map(|definition| {
                        let name =
                            crate::code_mode_description::normalize_identifier(definition.name());
                        match arguments(definition) {
                            args if args.is_empty() => format!("{name}()"),
                            args => format!("{name}({{ {args} }})"),
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                *description = format!("{description}\nDeferred nested tools, with their argument names (`toolSchema(name)` returns a tool's input schema): {names}.").into();
            }
            if code_only {
                *description = description
                    .replace("Use `tool_search`", "Use `tools.tool_search`")
                    .into();
            }
            if !self.full_exec_description {
                *description = description
                    .replace(
                        "Runs raw JavaScript -- no Node, no file system, no network access, no console.",
                        "Runs JavaScript inside the evaluator supplied by the embedding application.",
                    )
                    .into();
            }
        }
        let contract = (
            &visible,
            &summaries,
            &deferred,
            has_deferred_tools,
            code_only,
            self.full_exec_description,
        );
        finalize_resumable_specs(
            exec,
            self.exec_yield,
            self.cell_yield,
            self.output_budget,
            self.text_pins.as_ref(),
            &contract,
            prefer_direct,
        )
    }

    fn single_shot_specs(
        &self,
        code_mode_definitions: Vec<ToolDefinition>,
        code_mode_tool_names: &[(String, String)],
        has_deferred_tools: bool,
        code_only: bool,
        prefer_direct: bool,
    ) -> Vec<ToolDefinition> {
        let mut description = if prefer_direct {
            format!(
                "{EXEC_DESCRIPTION}\n{}",
                crate::code_mode_description::DIRECT_TOOL_GUIDANCE
            )
        } else {
            EXEC_DESCRIPTION.to_owned()
        };
        for definition in code_mode_definitions {
            if is_deferred(&definition) {
                continue;
            }
            let definition =
                crate::code_mode_description::augment_definition_for_code_mode(definition);
            description.push_str("\n\n- `tools.");
            description.push_str(definition.name());
            description.push_str("`: ");
            description.push_str(definition.description().trim());
        }
        if has_deferred_tools {
            description.push_str("\n\n");
            description.push_str(DEFERRED_TOOLS_DESCRIPTION);
        }
        if code_only {
            description = description.replace("Use `tool_search`", "Use `tools.tool_search`");
        }
        let mut specs = vec![ToolDefinition::custom(
            "exec",
            description,
            CustomToolFormat::grammar("lark", EXEC_GRAMMAR),
        )];
        if let Some(pins) = &self.text_pins {
            let contract = (code_mode_tool_names, has_deferred_tools, code_only);
            crate::pins::pin_code_mode(pins.as_ref(), &mut specs, &contract, prefer_direct);
        }
        specs
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn registered_code_mode_definitions(&self) -> Vec<ToolDefinition> {
        self.visible_local_definitions().collect()
    }

    #[must_use]
    pub fn supports_parallel_tool_calls(&self, name: &str) -> bool {
        self.local
            .iter()
            .find(|tool| &*tool.name == name)
            .is_some_and(|tool| tool.handler.supports_parallel_tool_calls())
    }

    fn hidden_host_tool(&self, name: &str) -> bool {
        self.policies
            .iter()
            .any(|policy| policy.hidden_host_tool(name))
    }

    #[must_use]
    pub fn is_code_only(&self) -> bool {
        self.tool_mode() == EmbeddedToolMode::CodeOnly
    }

    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        if self.local.iter().any(|tool| tool.name.as_ref() == name)
            || self.callable_tool_names.load().contains(name)
        {
            return true;
        }
        if let (Some(host), Some(session_id)) = (self.host(), &self.session_id)
            && let Ok(definitions) = host.tool_definitions(session_id)
        {
            let names: HashSet<_> = definitions
                .into_iter()
                .map(|definition| definition.name().to_owned())
                .filter(|name| !self.hidden_host_tool(name))
                .collect();
            let found = names.contains(name);
            self.callable_tool_names.store(Arc::new(names));
            return found;
        }
        false
    }

    pub async fn close_session(&self, session_id: &str) {
        for policy in &self.policies {
            policy.close_session(session_id).await;
        }
    }

    pub async fn hand_notices(
        &self,
        session_id: &str,
        wait: Duration,
    ) -> Result<JobNotices, CodeModeHostError> {
        match self.host() {
            Some(host) => host.notices(session_id, wait).await,
            None => Ok(JobNotices::default()),
        }
    }

    #[allow(clippy::unused_async)]
    pub async fn execute_tool(
        &self,
        name: &str,
        input: ToolInput,
        context: ToolContext<'_>,
    ) -> Result<ToolOutput, CodeModeHostError> {
        let context = stamp_context(self.tool_settings, context);
        crate::effects::gated(
            self.effect_gate.as_ref(),
            name,
            input,
            context,
            |input, context| self.run_tool(name, input, context),
        )
        .await
    }

    async fn run_tool(
        &self,
        name: &str,
        input: ToolInput,
        context: ToolContext<'_>,
    ) -> Result<ToolOutput, CodeModeHostError> {
        if self.is_code_only() {
            return Ok(ToolOutput::error(format!(
                "tool `{name}` requires Code Mode; no direct handler was invoked in this attempt. If this call was recovered, a previous attempt may have run with an unknown outcome; reconcile its effects before repeating through tools inside exec"
            )));
        }
        if let Some(tool) = self.local.iter().find(|tool| tool.name.as_ref() == name) {
            return Ok(tool
                .handler
                .execute(input, context)
                .await
                .unwrap_or_else(|error| ToolOutput::error(error.to_string())));
        }
        let Some(host) = self.host() else {
            return Ok(ToolOutput::error(format!(
                "tool `{name}` is unavailable because no embedded tool adapter is configured; no handler was invoked"
            )));
        };
        if !self.contains(name) {
            return Ok(ToolOutput::error(format!(
                "direct embedded tool `{name}` is unavailable"
            )));
        }
        if !self.direct || host.tool_mode() == EmbeddedToolMode::Direct {
            return host.execute_tool(name, input, context).await;
        }
        match hand_input(name, input) {
            Ok(input) => host.call(name, input, context).await,
            Err(output) => Ok(output),
        }
    }

    pub(crate) async fn run_code(
        &self,
        source: &str,
        context: ToolContext<'_>,
        observer: Option<&mut dyn CodeModeObserver>,
    ) -> Result<CodeModeExecution, CodeModeHostError> {
        let context = stamp_context(self.tool_settings, context);
        let Some(host) = self.host() else {
            return Ok(code_mode_unavailable("exec"));
        };
        let source = self.apply_cell_text(
            host,
            self.exec_yield,
            source,
            crate::code_mode_spec::source_yielding,
            crate::code_mode_spec::source_budgeted,
        );
        let deferred = crate::effects::Deferred::new(self.effect_gate.as_ref(), context, &source);
        let hook = deferred.as_ref().map(crate::effects::Deferred::hook);
        let context = context.with_cell_gate(hook.as_ref());
        let execution = if host.tool_mode() == EmbeddedToolMode::CodeOnly {
            host.adopt(context, self.cell_tools()).await;
            host.execute_with_local_tools(
                &source,
                context,
                self.cell_tools(),
                observer.map(|o| &mut *o as &mut dyn CodeModeObserver),
            )
            .await
        } else if let Some(observer) = observer {
            host.execute_with_updates(&source, context, observer).await
        } else {
            host.execute(&source, context).await
        };
        crate::effects::ended(deferred.as_deref(), &execution).await;
        execution
    }

    pub async fn execute_code(
        &self,
        source: &str,
        context: ToolContext<'_>,
    ) -> Result<CodeModeExecution, CodeModeHostError> {
        self.run_code(source, context, None).await
    }

    pub async fn execute_code_with_updates(
        &self,
        source: &str,
        context: ToolContext<'_>,
        observer: &mut dyn CodeModeObserver,
    ) -> Result<CodeModeExecution, CodeModeHostError> {
        self.run_code(source, context, Some(observer)).await
    }

    pub async fn execute_code_owned(
        &self,
        source: &str,
        context: OwnedToolContext,
    ) -> Result<CodeModeExecution, CodeModeHostError> {
        self.run_code(source, context.as_context(), None).await
    }

    pub async fn execute_code_owned_with_updates(
        &self,
        source: &str,
        context: OwnedToolContext,
        observer: &mut dyn CodeModeObserver,
    ) -> Result<CodeModeExecution, CodeModeHostError> {
        self.run_code(source, context.as_context(), Some(observer))
            .await
    }

    fn apply_cell_text<'a>(
        &self,
        host: &Arc<dyn CodeModeHost>,
        after: Option<Duration>,
        text: &'a str,
        yielding: fn(&'a str, Duration) -> Cow<'a, str>,
        budgeted: fn(&str, usize) -> Cow<'_, str>,
    ) -> Cow<'a, str> {
        if !host.supports_cells() {
            return Cow::Borrowed(text);
        }
        let text = match after {
            Some(after) => yielding(text, after),
            None => Cow::Borrowed(text),
        };
        match self.output_budget {
            Some(tokens) => match budgeted(&text, tokens) {
                Cow::Owned(budgeted) => Cow::Owned(budgeted),
                Cow::Borrowed(_) => text,
            },
            None => text,
        }
    }

    fn cell_tools(&self) -> Vec<Arc<dyn Tool>> {
        self.local
            .iter()
            .filter(|tool| tool.model_visible)
            .map(|tool| Arc::clone(&tool.handler))
            .collect()
    }

    pub async fn abandon(&self, call_id: &str) -> Result<Option<ToolOutput>, String> {
        match &self.effect_gate {
            Some(gate) => gate.abandon(call_id).await,
            None => Ok(None),
        }
    }

    pub async fn recover_tool(&self, name: &str, context: ToolContext<'_>) -> Option<ToolOutput> {
        self.recovery
            .as_ref()?
            .recover(name, stamp_context(self.tool_settings, context))
            .await
    }

    pub async fn recover_code(
        &self,
        context: ToolContext<'_>,
    ) -> Result<Option<CodeModeExecution>, CodeModeHostError> {
        let context = stamp_context(self.tool_settings, context);
        match self.host() {
            Some(host) if host.tool_mode() == EmbeddedToolMode::CodeOnly => {
                host.recover_with_local_tools(context, self.cell_tools())
                    .await
            }
            Some(host) => host.recover(context).await,
            None => Ok(None),
        }
    }

    pub async fn wait_for_code(
        &self,
        input: &str,
        context: ToolContext<'_>,
    ) -> Result<CodeModeExecution, CodeModeHostError> {
        self.wait_for_code_with_updates(input, context, &mut IgnoreUpdates)
            .await
    }

    pub async fn wait_for_code_with_updates(
        &self,
        input: &str,
        context: ToolContext<'_>,
        observer: &mut dyn CodeModeObserver,
    ) -> Result<CodeModeExecution, CodeModeHostError> {
        let context = stamp_context(self.tool_settings, context);
        let Some(host) = self.host() else {
            return Ok(code_mode_unavailable("wait"));
        };
        let input = self.apply_cell_text(
            host,
            self.cell_yield,
            input,
            crate::code_mode_spec::wait_yielding,
            crate::code_mode_spec::wait_budgeted,
        );
        if host.tool_mode() == EmbeddedToolMode::CodeOnly {
            host.adopt(context, self.cell_tools()).await;
        }
        host.wait_with_updates(&input, context, observer).await
    }
}

fn code_mode_unavailable(name: &str) -> CodeModeExecution {
    CodeModeExecution {
        cell: None,
        output: ToolOutput::error(format!(
            "`{name}` is unavailable because no embedded Code Mode adapter is configured; no code was executed"
        ))
        .output,
        success: false,
        nested_calls: Vec::new(),
        notifications: Vec::new(),
        truncated: false,
    }
}

impl EmbeddedToolRuntimeControl {
    fn target(&self) -> Option<(&Arc<dyn CodeModeHost>, &str)> {
        Some((hosted(self.host.as_ref())?, self.session_id.as_deref()?))
    }

    #[must_use]
    pub fn quiet(&self) -> bool {
        match (hosted(self.host.as_ref()), self.session_id.as_deref()) {
            (Some(host), Some(session_id)) => host.quiet(session_id),
            (Some(_), None) => false,
            (None, _) => true,
        }
    }

    pub async fn preempt_turn(&self) {
        if let Some((host, session_id)) = self.target()
            && let Err(error) = host.preempt_turn(session_id).await
        {
            nanocode_trace::warn!(target: "nanocode_tools", %error, "embedded Code Mode observation preemption failed");
        }
    }

    pub fn begin_turn(&self) {
        if let Some((host, session_id)) = self.target() {
            host.begin_turn(session_id);
        }
    }

    pub fn settle_preempt(&self) {
        if let Some((host, session_id)) = self.target() {
            host.settle_preempt(session_id);
        }
    }

    pub async fn cancel_turn(&self) {
        self.warn_if_err(
            "embedded Code Mode turn cancellation failed",
            |host, session_id| host.cancel_turn(session_id),
        )
        .await;
    }

    pub async fn detach_turn_with_updates(
        &self,
        observer: &mut (dyn FnMut(&str) -> Box<dyn CodeModeObserver> + Send),
    ) {
        if let Some((host, session_id)) = self.target() {
            host.detach_turn(session_id, observer);
        }
    }

    pub async fn cancel_turn_with_updates(&self, observer: &mut dyn CodeModeObserver) {
        self.warn_if_err(
            "embedded Code Mode turn cancellation failed",
            |host, session_id| host.cancel_turn_with_updates(session_id, observer),
        )
        .await;
    }

    pub async fn cancel_with_updates(&self, observer: &mut dyn CodeModeObserver) {
        self.warn_if_err(
            "embedded Code Mode cancellation failed",
            |host, session_id| host.cancel_with_updates(session_id, observer),
        )
        .await;
    }

    pub async fn cancel(&self) {
        self.warn_if_err(
            "embedded Code Mode cancellation failed",
            |host, session_id| host.cancel(session_id),
        )
        .await;
    }

    async fn warn_if_err<'a>(
        &'a self,
        message: &'static str,
        call: impl FnOnce(
            &'a Arc<dyn CodeModeHost>,
            &'a str,
        ) -> HostFuture<'a, Result<(), CodeModeHostError>>,
    ) {
        if let Some((host, session_id)) = self.target()
            && let Err(error) = call(host, session_id).await
        {
            nanocode_trace::warn!(target: "nanocode_code_mode", %error, "{message}");
        }
    }
}

fn summary(definition: &ToolDefinition) -> (String, String) {
    let description = definition.description().trim();
    let first = description
        .split_once(". ")
        .map_or(description, |(sentence, _)| sentence)
        .trim_end_matches('.');
    (
        crate::code_mode_description::normalize_identifier(definition.name()),
        format!("{first}. Arguments: {{ {} }}.", arguments(definition)),
    )
}

fn arguments(definition: &ToolDefinition) -> String {
    let schema = definition.parameters().map(|schema| schema.as_value());
    let required = schema
        .and_then(|schema| schema.get("required"))
        .and_then(serde_json::Value::as_array);
    schema
        .and_then(|schema| schema.get("properties"))
        .and_then(serde_json::Value::as_object)
        .map(|properties| {
            properties
                .keys()
                .map(|name| {
                    let needed = required.is_some_and(|required| {
                        required.iter().any(|value| value.as_str() == Some(name))
                    });
                    if needed {
                        name.clone()
                    } else {
                        format!("{name}?")
                    }
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}
