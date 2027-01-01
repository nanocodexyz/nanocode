use std::{borrow::Cow, time::Duration};

use nanocode_code_mode::{
    CodeModeToolset,
    remote::{CodeModeExecutors, Placement},
};
use nanocode_sync::{Atom, future::BoxFuture};
use nanocode_tool_contracts::ToolSettings;

use super::*;
use crate::{
    TextPins, ToolRecovery,
    code_mode_description::ExecLayout,
    effects::{Deferred, EffectGate, ended},
    embedded::{
        CodeModeHost, CodeModeHostError, EmbeddedToolRuntime, EmbeddedToolRuntimeControl,
        JobNotices,
    },
    workspace_runtime::WorkspaceExecutor,
    wrap::{
        IgnoreUpdates, finalize_resumable_specs, hand_input, order_model_specs, stamp_context,
        stamp_owned_context,
    },
};

type ExecFuture<'a, T = CodeModeExecution> = BoxFuture<'a, Result<T, CodeModeHostError>>;

pub struct ToolRuntime {
    inner: Runtime,
    recovery: Option<Arc<dyn ToolRecovery>>,
    effect_gate: Option<Arc<dyn EffectGate>>,
    tool_settings: ToolSettings,
    web_search: bool,
}

enum Runtime {
    Native(NativeToolRuntime),
    Host(EmbeddedToolRuntime),
}

#[derive(Clone)]
pub struct ToolRuntimeControl {
    inner: RuntimeControl,
}

#[derive(Clone)]
enum RuntimeControl {
    Native(NativeToolRuntimeControl),
    Host(EmbeddedToolRuntimeControl),
}

impl ToolRuntime {
    pub async fn abandon(&self, call_id: &str) -> Result<Option<ToolOutput>, String> {
        match &self.effect_gate {
            Some(gate) => gate.abandon(call_id).await,
            None => Ok(None),
        }
    }

    async fn barrier(&self) -> Result<(), CodeModeHostError> {
        let Some(gate) = &self.effect_gate else {
            return Ok(());
        };
        if let Runtime::Host(runtime) = &self.inner
            && runtime.carries_barrier()
        {
            return Ok(());
        }
        gate.settle().await.map_err(|issue| {
            CodeModeHostError::unsent(format!(
                "the turn log was not saved: {issue}; the cell was not started"
            ))
        })
    }

    pub fn new(workspace: impl Into<PathBuf>, builtin_tools: Vec<Arc<dyn Tool>>) -> Self {
        Self {
            inner: Runtime::Native(NativeToolRuntime::new_inner(
                workspace.into(),
                builtin_tools,
                None,
            )),
            recovery: None,
            effect_gate: None,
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
        let inner = if tools.config.embedded_host.is_some() {
            Runtime::Host(EmbeddedToolRuntime::new_with_tools(
                workspace,
                builtin_tools,
                tools,
            ))
        } else {
            Runtime::Native(NativeToolRuntime::new_with_tools(
                workspace,
                builtin_tools,
                tools,
            ))
        };
        Self {
            inner,
            recovery: tools.recovery(),
            effect_gate: tools.effect_gate(),
            tool_settings: tools.tool_settings(),
            web_search: tools.web_search_enabled(),
        }
    }

    #[doc(hidden)]
    #[must_use]
    pub fn holds_nested_metadata(&self) -> bool {
        match &self.inner {
            Runtime::Native(runtime) => runtime.registry.holds_nested_metadata(),
            Runtime::Host(_) => false,
        }
    }

    #[doc(hidden)]
    #[must_use]
    pub fn nested_tool_metadata(&self) -> Arc<[Arc<Value>]> {
        match &self.inner {
            Runtime::Native(runtime) => runtime.registry.shared_nested_tool_metadata(),
            Runtime::Host(_) => Arc::from([]),
        }
    }

    #[must_use]
    pub fn control(&self) -> ToolRuntimeControl {
        ToolRuntimeControl {
            inner: match &self.inner {
                Runtime::Native(runtime) => RuntimeControl::Native(runtime.control()),
                Runtime::Host(runtime) => RuntimeControl::Host(runtime.control()),
            },
        }
    }

    pub fn default_shell_name(&self) -> &str {
        match &self.inner {
            Runtime::Native(runtime) => &runtime.default_shell_name,
            Runtime::Host(runtime) => runtime.default_shell_name(),
        }
    }

    pub fn working_directory(&self) -> &str {
        match &self.inner {
            Runtime::Native(runtime) => &runtime.working_directory,
            Runtime::Host(runtime) => runtime.working_directory(),
        }
    }

    #[must_use]
    pub fn context_shell(&self) -> Arc<str> {
        match &self.inner {
            Runtime::Native(runtime) => Arc::clone(&runtime.default_shell_name),
            Runtime::Host(runtime) => runtime.context_shell(),
        }
    }

    #[must_use]
    pub fn context_directory(&self) -> Arc<str> {
        match &self.inner {
            Runtime::Native(runtime) => Arc::clone(&runtime.working_directory),
            Runtime::Host(runtime) => runtime.context_directory(),
        }
    }

    pub fn is_code_only(&self) -> bool {
        match &self.inner {
            Runtime::Native(runtime) => runtime.is_code_only(),
            Runtime::Host(runtime) => runtime.is_code_only(),
        }
    }

    #[must_use]
    pub fn running_tasks(&self) -> Vec<crate::contract::RunningTask> {
        match &self.inner {
            Runtime::Native(runtime) => runtime
                .workspace
                .iter()
                .flat_map(|workspace| workspace.tools())
                .flat_map(|tool| tool.running_tasks())
                .collect(),
            Runtime::Host(_) => Vec::new(),
        }
    }

    pub fn model_specs(&self, session_id: &str) -> Vec<ToolDefinition> {
        match &self.inner {
            Runtime::Native(runtime) => runtime.model_specs(),
            Runtime::Host(runtime) => runtime.model_specs(session_id),
        }
    }

    pub fn try_model_specs(&self, session_id: &str) -> Result<Vec<ToolDefinition>, String> {
        match &self.inner {
            Runtime::Native(runtime) => Ok(runtime.model_specs()),
            Runtime::Host(runtime) => runtime.try_model_specs(session_id),
        }
    }

    pub(crate) fn model_contract(
        &self,
        session_id: &str,
    ) -> (Vec<ToolDefinition>, Vec<(String, String)>) {
        match &self.inner {
            Runtime::Native(runtime) => (
                runtime.model_specs(),
                runtime.registry.code_mode_tool_names(),
            ),
            Runtime::Host(runtime) => runtime.model_contract(session_id),
        }
    }

    pub(crate) fn try_model_contract(
        &self,
        session_id: &str,
    ) -> Result<(Vec<ToolDefinition>, Vec<(String, String)>), String> {
        match &self.inner {
            Runtime::Native(_) => Ok(self.model_contract(session_id)),
            Runtime::Host(runtime) => runtime.try_model_contract(session_id),
        }
    }

    #[doc(hidden)]
    pub fn registered_code_mode_definitions(&self) -> Vec<ToolDefinition> {
        match &self.inner {
            Runtime::Native(runtime) => runtime.registry.registered_code_mode_definitions(),
            Runtime::Host(runtime) => runtime.registered_code_mode_definitions(),
        }
    }

    pub fn supports_parallel_tool_calls(&self, name: &str) -> bool {
        match &self.inner {
            Runtime::Native(runtime) => runtime.registry.supports_parallel_tool_calls(name),
            Runtime::Host(runtime) => runtime.supports_parallel_tool_calls(name),
        }
    }

    pub fn contains(&self, name: &str) -> bool {
        match &self.inner {
            Runtime::Native(runtime) => runtime.registry.contains(name),
            Runtime::Host(runtime) => runtime.contains(name),
        }
    }

    async fn run_code(
        &self,
        source: &str,
        context: OwnedToolContext,
        observer: Option<&mut dyn CodeModeObserver>,
    ) -> Result<CodeModeExecution, CodeModeHostError> {
        let context = stamp_owned_context(self.tool_settings, context);
        self.barrier().await?;
        let deferred = Deferred::new(self.effect_gate.as_ref(), context.as_context(), source);
        let context = context.with_cell_gate(deferred.as_ref().map(Deferred::hook));
        let execution = match &self.inner {
            Runtime::Native(runtime) => runtime.execute_routed(source, context, observer).await,
            Runtime::Host(runtime) => {
                runtime
                    .run_code(source, context.as_context(), observer)
                    .await
            }
        };
        ended(deferred.as_deref(), &execution).await;
        execution
    }

    pub fn execute_code<'call>(
        &'call self,
        source: &'call str,
        context: ToolContext<'call>,
    ) -> ExecFuture<'call> {
        Box::pin(self.run_code(source, OwnedToolContext::from_context(context), None))
    }

    pub fn execute_code_with_updates<'call>(
        &'call self,
        source: &'call str,
        context: ToolContext<'call>,
        observer: &'call mut dyn CodeModeObserver,
    ) -> ExecFuture<'call> {
        Box::pin(self.run_code(
            source,
            OwnedToolContext::from_context(context),
            Some(observer),
        ))
    }

    pub fn execute_code_owned<'call>(
        &'call self,
        source: &'call str,
        context: OwnedToolContext,
    ) -> ExecFuture<'call> {
        Box::pin(self.run_code(source, context, None))
    }

    pub fn execute_code_owned_with_updates<'call>(
        &'call self,
        source: &'call str,
        context: OwnedToolContext,
        observer: &'call mut dyn CodeModeObserver,
    ) -> ExecFuture<'call> {
        Box::pin(self.run_code(source, context, Some(observer)))
    }

    pub fn wait_for_code<'call>(
        &'call self,
        input: &'call str,
        context: ToolContext<'call>,
    ) -> ExecFuture<'call> {
        Box::pin(async move {
            self.wait_for_code_with_updates(input, context, &mut IgnoreUpdates)
                .await
        })
    }

    pub fn wait_for_code_with_updates<'call>(
        &'call self,
        input: &'call str,
        context: ToolContext<'call>,
        observer: &'call mut dyn CodeModeObserver,
    ) -> ExecFuture<'call> {
        let context = stamp_context(self.tool_settings, context);
        Box::pin(async move {
            self.barrier().await?;
            match &self.inner {
                Runtime::Native(runtime) => {
                    runtime.wait_with_updates(input, context, observer).await
                }
                Runtime::Host(runtime) => {
                    runtime
                        .wait_for_code_with_updates(input, context, observer)
                        .await
                }
            }
        })
    }

    pub fn recover_code<'call>(
        &'call self,
        context: ToolContext<'call>,
    ) -> ExecFuture<'call, Option<CodeModeExecution>> {
        let context = stamp_context(self.tool_settings, context);
        Box::pin(async move {
            match &self.inner {
                Runtime::Native(runtime) => runtime.recover_code(context).await,
                Runtime::Host(runtime) => runtime.recover_code(context).await,
            }
        })
    }

    pub fn recover_tool<'call>(
        &'call self,
        name: &'call str,
        context: ToolContext<'call>,
    ) -> BoxFuture<'call, Option<ToolOutput>> {
        let context = stamp_context(self.tool_settings, context);
        Box::pin(async move {
            match &self.inner {
                Runtime::Native(_) => self.recovery.as_ref()?.recover(name, context).await,
                Runtime::Host(runtime) => runtime.recover_tool(name, context).await,
            }
        })
    }

    pub fn execute_tool<'call>(
        &'call self,
        name: &'call str,
        input: ToolInput,
        context: ToolContext<'call>,
    ) -> ExecFuture<'call, ToolOutput> {
        let context = stamp_context(self.tool_settings, context);
        Box::pin(async move {
            match &self.inner {
                Runtime::Native(runtime) => {
                    crate::effects::gated(
                        self.effect_gate.as_ref(),
                        name,
                        input,
                        context,
                        |input, context| runtime.execute_tool(name, input, context),
                    )
                    .await
                }
                Runtime::Host(runtime) => runtime.execute_tool(name, input, context).await,
            }
        })
    }

    #[doc(hidden)]
    pub fn execute_nested_tool<'call>(
        &'call self,
        name: &'call str,
        input: Value,
        context: ToolContext<'call>,
    ) -> BoxFuture<'call, ToolOutput> {
        let context = stamp_context(self.tool_settings, context);
        match &self.inner {
            Runtime::Native(runtime) => {
                Box::pin(runtime.registry.execute_nested(name, input, context))
            }
            Runtime::Host(_) => Box::pin(async move {
                ToolOutput::error(format!(
                    "`{name}` cannot run here for another hand because this runtime delegates Code Mode to its own host"
                ))
            }),
        }
    }

    #[must_use]
    pub fn session_notices(&self, session_id: &str) -> Vec<String> {
        match &self.inner {
            Runtime::Native(runtime) => runtime.registry.session_notices(session_id),
            Runtime::Host(_) => Vec::new(),
        }
    }

    pub async fn session_notice(&self, session_id: &str) {
        match &self.inner {
            Runtime::Native(runtime) => runtime.registry.session_notice(session_id).await,
            Runtime::Host(_) => std::future::pending().await,
        }
    }

    #[must_use]
    pub fn session_busy(&self, session_id: &str) -> bool {
        match &self.inner {
            Runtime::Native(runtime) => runtime.registry.session_busy(session_id),
            Runtime::Host(_) => false,
        }
    }

    pub async fn close_session(&self, session_id: &str) {
        match &self.inner {
            Runtime::Native(runtime) => {
                for policy in &runtime.registry.policies {
                    policy.close_session(session_id).await;
                }
            }
            Runtime::Host(runtime) => runtime.close_session(session_id).await,
        }
    }

    pub async fn hand_notices(
        &self,
        session_id: &str,
        wait: Duration,
    ) -> Result<JobNotices, CodeModeHostError> {
        match &self.inner {
            Runtime::Native(runtime) => match &runtime.executors {
                Some(executors) => executors.notices(session_id, wait).await,
                None => Ok(JobNotices::default()),
            },
            Runtime::Host(runtime) => runtime.hand_notices(session_id, wait).await,
        }
    }
}

impl ToolRuntimeControl {
    #[must_use]
    pub fn quiet(&self) -> bool {
        match &self.inner {
            RuntimeControl::Native(control) => control.quiet(),
            RuntimeControl::Host(control) => control.quiet(),
        }
    }

    pub fn settle_preempt(&self) {
        match &self.inner {
            RuntimeControl::Native(control) => control.settle_preempt(),
            RuntimeControl::Host(control) => control.settle_preempt(),
        }
    }

    pub fn preempt_turn<'call>(&'call self) -> BoxFuture<'call, ()> {
        Box::pin(async move {
            match &self.inner {
                RuntimeControl::Native(control) => control.preempt_turn().await,
                RuntimeControl::Host(control) => control.preempt_turn().await,
            }
        })
    }

    pub fn begin_turn(&self) {
        match &self.inner {
            RuntimeControl::Native(control) => control.begin_turn(),
            RuntimeControl::Host(control) => control.begin_turn(),
        }
    }

    pub fn detach_turn_with_updates<'call>(
        &'call self,
        observer: &'call mut (dyn FnMut(&str) -> Box<dyn CodeModeObserver> + Send),
    ) -> BoxFuture<'call, ()> {
        Box::pin(async move {
            match &self.inner {
                RuntimeControl::Native(control) => control.detach_turn_with_updates(observer).await,
                RuntimeControl::Host(control) => control.detach_turn_with_updates(observer).await,
            }
        })
    }

    pub fn cancel_turn<'call>(&'call self) -> BoxFuture<'call, ()> {
        Box::pin(async move {
            match &self.inner {
                RuntimeControl::Native(control) => control.cancel_scope(true, None).await,
                RuntimeControl::Host(control) => control.cancel_turn().await,
            }
        })
    }

    pub fn cancel_turn_with_updates<'call>(
        &'call self,
        observer: &'call mut dyn CodeModeObserver,
    ) -> BoxFuture<'call, ()> {
        Box::pin(async move {
            match &self.inner {
                RuntimeControl::Native(control) => control.cancel_scope(true, Some(observer)).await,
                RuntimeControl::Host(control) => control.cancel_turn_with_updates(observer).await,
            }
        })
    }

    pub fn cancel<'call>(&'call self) -> BoxFuture<'call, ()> {
        Box::pin(async move {
            match &self.inner {
                RuntimeControl::Native(control) => control.cancel_scope(false, None).await,
                RuntimeControl::Host(control) => control.cancel().await,
            }
        })
    }

    pub fn cancel_with_updates<'call>(
        &'call self,
        observer: &'call mut dyn CodeModeObserver,
    ) -> BoxFuture<'call, ()> {
        Box::pin(async move {
            match &self.inner {
                RuntimeControl::Native(control) => {
                    control.cancel_scope(false, Some(observer)).await
                }
                RuntimeControl::Host(control) => control.cancel_with_updates(observer).await,
            }
        })
    }
}

struct NativeToolRuntime {
    registry: Arc<ToolRegistry>,
    exposure: Option<ToolExposure>,
    prefer_direct: bool,
    deferred_tools_guidance_enabled: bool,
    code_mode: code_mode::CodeModeRuntime,
    workspace: Option<Arc<dyn WorkspaceExecutor>>,
    current_turn: Arc<AtomicU64>,
    default_shell_name: Arc<str>,
    working_directory: Arc<str>,
    executors: Option<CodeModeExecutors>,
    sessions: Arc<Atom<HashSet<Arc<str>>>>,
    text_pins: Option<Arc<dyn TextPins>>,
    layout: ExecLayout,
    cell_yield: Option<Duration>,
    exec_yield: Option<Duration>,
    output_budget: Option<usize>,
}

#[derive(Clone)]
struct NativeToolRuntimeControl {
    code_mode: code_mode::CodeModeControl,
    workspace: Option<Arc<dyn WorkspaceExecutor>>,
    current_turn: Arc<AtomicU64>,
    executors: Option<CodeModeExecutors>,
    sessions: Arc<Atom<HashSet<Arc<str>>>>,
    metadata: Arc<super::registry::HeldMetadata>,
}

impl NativeToolRuntime {
    fn new_with_tools(
        workspace: impl Into<PathBuf>,
        builtin_tools: Vec<Arc<dyn Tool>>,
        tools: &Tools,
    ) -> Self {
        let source = tools
            .workspace_source()
            .filter(|_| tools.workspace_enabled());
        let root = source.map_or_else(|| workspace.into(), |source| source.root().to_owned());
        let executor =
            source.map(|source| source.create(tools.process_environment().as_ref().clone(), None));
        Self::new_inner(root, builtin_tools, executor).with_tools(tools)
    }

    fn new_inner(
        workspace: PathBuf,
        builtin_tools: Vec<Arc<dyn Tool>>,
        executor: Option<Arc<dyn WorkspaceExecutor>>,
    ) -> Self {
        let current_turn = Arc::new(AtomicU64::new(0));
        let mut handlers = executor
            .as_ref()
            .map_or_else(Vec::new, |workspace| workspace.tools());
        handlers.extend(builtin_tools);
        Self {
            registry: Arc::new(ToolRegistry::from_ordered(handlers)),
            exposure: None,
            prefer_direct: false,
            deferred_tools_guidance_enabled: false,
            code_mode: code_mode::CodeModeRuntime::new_with_turn(Arc::clone(&current_turn)),
            workspace: executor,
            current_turn,
            default_shell_name: Arc::from(nanocode_home::shell::default_shell_name()),
            working_directory: Arc::from(workspace.to_string_lossy().into_owned()),
            executors: None,
            sessions: Arc::default(),
            text_pins: None,
            layout: ExecLayout::default(),
            cell_yield: None,
            exec_yield: None,
            output_budget: None,
        }
    }

    fn with_tools(mut self, tools: &Tools) -> Self {
        tools.start_providers();
        self.text_pins.clone_from(&tools.config.text_pins);
        self.prefer_direct |= tools.prefers_direct();
        self.layout.clone_from(&tools.config.code_tools_layout);
        let registry = Arc::make_mut(&mut self.registry);
        registry.exclude_code_tools(&tools.native.excluded_code_tools);
        for policy in tools.code_mode_policies() {
            if !registry
                .policies
                .iter()
                .any(|existing| Arc::ptr_eq(existing, &policy))
            {
                registry.add_policy(policy);
            }
        }
        if self.exposure.is_none() {
            let exposure = tools.exposure();
            self.exposure = Some(exposure);
            registry.set_all_exposures(exposure);
        }
        self.deferred_tools_guidance_enabled |= tools.native.deferred_tools_guidance_enabled;
        registry.extend(tools.registered.iter().map(|tool| {
            (
                Arc::clone(&tool.handler),
                tool.exposure.unwrap_or_else(|| tools.exposure()),
            )
        }));
        registry.extend(
            tools
                .native
                .provider_direct
                .iter()
                .cloned()
                .map(|tool| (tool, tools.exposure())),
        );
        registry
            .providers
            .extend(tools.native.providers.iter().cloned());
        registry.route_workspaces(
            &tools.native.remote_runners,
            tools.native.process_route_store.clone(),
            tools.native.runner_pool.as_ref(),
        );
        if let Some(holds) = tools.holds() {
            registry.hold(&holds);
        }
        if tools.native.without_escalation {
            registry.without_escalation();
        }
        if let Some(working_directory) = &tools.native.working_directory {
            self.working_directory = Arc::clone(working_directory);
        }
        if let Some(default_shell) = &tools.native.default_shell {
            self.default_shell_name = Arc::clone(default_shell);
        }
        self.executors =
            tools
                .native
                .code_mode_executors
                .as_ref()
                .map(|executors| match tools.session() {
                    Some(session) => executors.for_session(
                        session.session_id(),
                        session.root_session_id(),
                        tools.backend(),
                    ),
                    None => executors.clone(),
                });
        if let Some(journals) = &tools.native.cell_journals {
            if let Some(session) = tools.session()
                && session.session_id() == session.root_session_id()
            {
                journals.preempt_recovery(session.session_id());
            }
            self.code_mode.set_journals(journals.clone());
        }
        if let Some(limit) = tools.native.nested_call_limit {
            self.code_mode.set_nested_call_limit(limit);
        }
        if let Some(guard) = tools.native.cell_guard {
            self.code_mode.set_cell_guard(guard);
        }
        if let Some(after) = tools.config.cell_yield {
            self.code_mode.set_default_yield(after);
            self.cell_yield = Some(after);
        }
        if let Some(after) = tools.exec_yield() {
            self.code_mode.set_exec_yield(after);
            self.exec_yield = Some(after);
        }
        self.output_budget = tools.output_budget();
        registry.also_direct(&tools.config.direct_code_tools);
        registry.hand_calls = tools
            .native
            .hand_calls
            .clone()
            .or_else(|| self.executors.as_ref().map(CodeModeExecutors::calls));
        registry.hand_authorizer = tools.native.hand_authorizer.clone();
        self
    }

    fn track(&self, session_id: &str) {
        if !self.sessions.read(|sessions| sessions.contains(session_id)) {
            self.sessions.update(|sessions| {
                if !sessions.contains(session_id) {
                    sessions.insert(Arc::from(session_id));
                }
            });
        }
    }

    fn placement(&self, session_id: &str) -> Placement {
        let Some(executors) = &self.executors else {
            return Placement::Local;
        };
        self.track(session_id);
        executors.placement(session_id)
    }

    async fn ready_placement(&self, session_id: &str) -> Placement {
        let Some(executors) = &self.executors else {
            return Placement::Local;
        };
        self.track(session_id);
        executors.ready_placement(session_id).await
    }

    fn record(&self, session_id: &str, executor: Option<&Arc<str>>, execution: &CodeModeExecution) {
        if let Some(executors) = &self.executors {
            executors.record(session_id, executor, execution);
        }
    }

    fn callbacks(
        &self,
        host: Option<&Arc<dyn CodeModeHost>>,
        session_id: &str,
    ) -> Vec<Arc<dyn Tool>> {
        let Some(host) = host else {
            return Vec::new();
        };
        let remote: HashSet<_> = host
            .tool_definitions(session_id)
            .unwrap_or_default()
            .iter()
            .map(|definition| definition.name().to_owned())
            .collect();
        self.registry.callback_tools(&remote)
    }

    async fn execute_routed(
        &self,
        source: &str,
        context: OwnedToolContext,
        observer: Option<&mut dyn CodeModeObserver>,
    ) -> Result<CodeModeExecution, CodeModeHostError> {
        let source = self.output_budget.map_or(Cow::Borrowed(source), |tokens| {
            code_mode::source_budgeted(source, tokens)
        });
        let source = source.as_ref();
        if let (Some(executors), Placement::Hand(hand)) = (
            &self.executors,
            self.ready_placement(&context.session_id).await,
        ) {
            let tools = self.callbacks(hand.host.as_ref(), &context.session_id);
            let source = self.exec_yield.map_or(Cow::Borrowed(source), |after| {
                code_mode::source_yielding(source, after)
            });
            return Ok(executors
                .execute_on(hand, tools, &source, context.as_context(), observer)
                .await);
        }
        let session_id = self.executors.is_some().then(|| context.session_id.clone());
        self.code_mode.adopt(self.registry.clone(), &context).await;
        let execution = match observer {
            Some(observer) => {
                self.code_mode
                    .execute_with_updates(source, self.registry.clone(), context, observer)
                    .await
            }
            None => {
                self.code_mode
                    .execute(source, self.registry.clone(), context)
                    .await
            }
        };
        if let Some(session_id) = session_id {
            self.record(&session_id, None, &execution);
        }
        Ok(execution)
    }

    fn control(&self) -> NativeToolRuntimeControl {
        NativeToolRuntimeControl {
            code_mode: self.code_mode.control(),
            workspace: self.workspace.clone(),
            current_turn: Arc::clone(&self.current_turn),
            executors: self.executors.clone(),
            sessions: Arc::clone(&self.sessions),
            metadata: self.registry.held_metadata(),
        }
    }

    fn is_code_only(&self) -> bool {
        !self.prefer_direct && self.exposure.unwrap_or_default() == ToolExposure::CodeModeOnly
    }

    fn code_mode_specs(&self) -> Vec<ToolDefinition> {
        let exposure = self.exposure.unwrap_or_default();
        if exposure == ToolExposure::DirectOnly {
            return Vec::new();
        }
        let catalog = self.registry.catalog();
        let nested = &catalog.ordered;
        let provider_summaries = self.registry.code_mode_tool_summaries();
        let exec = if self.prefer_direct {
            if nested.is_empty() && self.registry.providers.is_empty() && self.executors.is_none() {
                return Vec::new();
            }
            crate::code_mode_spec::exec_spec_for_fallback(
                nested,
                &provider_summaries,
                self.deferred_tools_guidance_enabled,
                false,
                &self.layout,
            )
        } else {
            code_mode::exec_spec_with(
                nested,
                &provider_summaries,
                self.deferred_tools_guidance_enabled,
                exposure == ToolExposure::CodeModeOnly,
                false,
                &self.layout,
            )
        };
        let contract = (
            nested,
            &provider_summaries,
            self.deferred_tools_guidance_enabled,
            exposure == ToolExposure::CodeModeOnly,
        );
        finalize_resumable_specs(
            exec,
            self.exec_yield,
            self.cell_yield,
            self.output_budget,
            self.text_pins.as_ref(),
            &contract,
            self.prefer_direct,
        )
    }

    fn model_specs(&self) -> Vec<ToolDefinition> {
        let native = self.code_mode_specs();
        if self.is_code_only() && self.registry.direct_definitions().next().is_none() {
            return native;
        }
        let mut direct_definitions: Vec<ToolDefinition> = self
            .registry
            .direct_definitions()
            .filter(|definition| !matches!(definition, ToolDefinition::ToolSearch { .. }))
            .cloned()
            .collect();
        if !crate::sim::mutated(crate::sim::Mutation::DirectToolsUnsorted) {
            crate::code_mode_order::sort_definitions(&mut direct_definitions);
        }
        let mut direct = group_direct_code_mode_definitions(
            direct_definitions,
            &self.registry.catalog().names,
            &self.registry.policies,
            self.prefer_direct,
        );
        if self.exposure.unwrap_or_default() != ToolExposure::CodeModeOnly {
            direct.extend(
                self.registry
                    .definitions()
                    .iter()
                    .filter(|definition| matches!(definition, ToolDefinition::ToolSearch { .. }))
                    .cloned(),
            );
        }
        order_model_specs(direct, native, self.prefer_direct)
    }

    async fn wait_with_updates(
        &self,
        input: &str,
        context: ToolContext<'_>,
        observer: &mut dyn CodeModeObserver,
    ) -> Result<CodeModeExecution, CodeModeHostError> {
        let input = self.output_budget.map_or(Cow::Borrowed(input), |tokens| {
            code_mode::wait_budgeted(input, tokens)
        });
        let input = input.as_ref();
        self.code_mode
            .adopt(
                self.registry.clone(),
                &OwnedToolContext::from_context(context),
            )
            .await;
        let Some(executors) = &self.executors else {
            return Ok(self
                .code_mode
                .wait_with_updates(input, context, observer)
                .await);
        };
        let input = self.cell_yield.map_or(Cow::Borrowed(input), |after| {
            code_mode::wait_yielding(input, after)
        });
        let input = input.as_ref();
        let session_id = context.session_id();
        self.track(session_id);
        let places = executors.wait_route(session_id);
        let remaining = places.len();
        let mut failure = None;
        let mut missing = None;
        for (index, place) in places.into_iter().enumerate() {
            let execution = match &place {
                None => {
                    self.code_mode
                        .wait_with_updates(input, context, &mut *observer)
                        .await
                }
                Some(name) => {
                    let waited = match executors.connected(name) {
                        Ok(host) => host.wait_with_updates(input, context, &mut *observer).await,
                        Err(error) => Err(error),
                    };
                    match waited {
                        Ok(execution) => execution,
                        Err(error) => {
                            failure = Some(error);
                            continue;
                        }
                    }
                }
            };
            if CodeModeExecutors::missing_cell(&execution) && index + 1 < remaining {
                missing = Some(execution);
                continue;
            }
            executors.record(session_id, place.as_ref(), &execution);
            return Ok(execution);
        }
        Ok(match (missing, failure) {
            (Some(execution), _) => execution,
            (None, Some(error)) => CodeModeExecutors::failed(&error),
            (None, None) => CodeModeExecutors::failed(&CodeModeHostError::new(
                "no Code Mode placement is available for this session",
            )),
        })
    }

    async fn recover_code(
        &self,
        context: ToolContext<'_>,
    ) -> Result<Option<CodeModeExecution>, CodeModeHostError> {
        let session_id = context.session_id();
        let local = self
            .code_mode
            .recover_with_updates(
                self.registry.clone(),
                OwnedToolContext::from_context(context),
                &mut IgnoreUpdates,
            )
            .await;
        if let Some(execution) = &local {
            self.record(session_id, None, execution);
        }
        let Some(executors) = &self.executors else {
            return Ok(local);
        };
        self.track(session_id);
        if local.is_some() {
            return Ok(local);
        }
        match executors.recover(context).await {
            Ok(Some(execution)) => Ok(Some(execution)),
            Err(error) if error.is_unsent() => {
                if self.code_mode.never_recorded(session_id, context.call_id()) {
                    Err(error)
                } else {
                    Ok(None)
                }
            }
            other => other,
        }
    }

    async fn execute_tool(
        &self,
        name: &str,
        input: ToolInput,
        context: ToolContext<'_>,
    ) -> Result<ToolOutput, CodeModeHostError> {
        if self.registry.workspace_tool(name)
            && let Placement::Hand(hand) = self.placement(context.session_id())
        {
            if let Some(executors) = &self.executors
                && (self.exposure.unwrap_or_default() == ToolExposure::DirectOnly
                    || (self.prefer_direct
                        && self
                            .registry
                            .direct_definitions()
                            .any(|tool| tool.name() == name)))
            {
                return Ok(match hand_input(name, input) {
                    Ok(input) => executors.call_on(&hand.name, name, input, context).await,
                    Err(output) => output,
                });
            }
            return Ok(ToolOutput::error(format!(
                "Code Mode for this session runs on hand {}; call `tools.{name}` inside exec to run it there. No direct handler was invoked.",
                hand.name
            )));
        }
        Ok(self.registry.execute_direct(name, input, context).await)
    }
}

fn group_direct_code_mode_definitions(
    definitions: Vec<ToolDefinition>,
    code_mode_names: &HashSet<String>,
    policies: &[Arc<dyn crate::CodeModeToolPolicy>],
    prefer_direct: bool,
) -> Vec<ToolDefinition> {
    let mut grouped = Vec::<ToolDefinition>::new();
    for definition in definitions {
        let canonical_name = definition.name().to_owned();
        let mut definition = if !prefer_direct && code_mode_names.contains(&canonical_name) {
            crate::policy::augment_direct_definition(policies, definition)
        } else {
            definition
        };
        let Some((namespace, name)) = canonical_name.rsplit_once("__") else {
            grouped.push(definition);
            continue;
        };
        if namespace.is_empty() || name.is_empty() {
            grouped.push(definition);
            continue;
        }
        let ToolDefinition::Function {
            name: direct_name, ..
        } = &mut definition
        else {
            grouped.push(definition);
            continue;
        };
        *direct_name = name.into();
        if let Some(ToolDefinition::Namespace { tools, .. }) = grouped.iter_mut().find(
            |group| matches!(group, ToolDefinition::Namespace { name, .. } if &**name == namespace),
        ) {
            tools.push(definition);
        } else {
            grouped.push(ToolDefinition::namespace(
                namespace,
                format!("Tools in the {namespace} namespace."),
                [definition],
            ));
        }
    }
    grouped
}

impl NativeToolRuntimeControl {
    fn sessions(&self) -> Vec<Arc<str>> {
        self.sessions
            .read(|sessions| sessions.iter().cloned().collect())
    }

    fn remote(&self) -> Vec<(Arc<str>, Arc<dyn CodeModeHost>)> {
        let Some(executors) = &self.executors else {
            return Vec::new();
        };
        self.sessions()
            .into_iter()
            .flat_map(|session| {
                executors
                    .touched(&session)
                    .into_iter()
                    .map(move |host| (Arc::clone(&session), host))
            })
            .collect()
    }

    fn quiet(&self) -> bool {
        self.code_mode.quiet()
            && self
                .remote()
                .iter()
                .all(|(session, host)| host.quiet(session))
            && self
                .workspace
                .iter()
                .flat_map(|workspace| workspace.tools())
                .all(|tool| tool.running_tasks().is_empty())
    }

    fn settle_preempt(&self) {
        self.code_mode.settle_preempt();
        for (session, host) in self.remote() {
            host.settle_preempt(&session);
        }
    }

    async fn preempt_turn(&self) {
        self.code_mode.preempt_turn();
        for (session, host) in self.remote() {
            if let Err(error) = host.preempt_turn(&session).await {
                nanocode_trace::warn!(target: "nanocode_code_mode", %error, "remote Code Mode preemption failed");
            }
        }
    }

    fn begin_turn(&self) {
        let _ = self
            .current_turn
            .try_update(Ordering::AcqRel, Ordering::Acquire, |turn| {
                Some(turn.saturating_add(1))
            });
        self.code_mode.begin_turn();
        if !crate::sim::mutated(crate::sim::Mutation::TurnKeepsMetadata) {
            self.metadata.release();
        }
        for (session, host) in self.remote() {
            host.begin_turn(&session);
        }
    }

    async fn detach_turn_with_updates(
        &self,
        observer: &mut (dyn FnMut(&str) -> Box<dyn CodeModeObserver> + Send),
    ) {
        let turn_id = self.current_turn.load(Ordering::Acquire);
        self.code_mode.detach_turn(turn_id, &mut *observer).await;
        for (session, host) in self.remote() {
            host.detach_turn(&session, &mut *observer);
        }
    }

    async fn cancel_scope(&self, turn_only: bool, mut observer: Option<&mut dyn CodeModeObserver>) {
        if turn_only {
            let turn_id = self.current_turn.load(Ordering::Acquire);
            self.code_mode
                .terminate_turn(
                    turn_id,
                    match observer {
                        Some(ref mut o) => Some(&mut **o),
                        None => None,
                    },
                )
                .await;
        } else {
            self.code_mode
                .terminate_all(match observer {
                    Some(ref mut o) => Some(&mut **o),
                    None => None,
                })
                .await;
            if let Some(workspace) = &self.workspace {
                workspace.cancel().await;
            }
        }
        let message = if turn_only {
            "remote Code Mode turn cancellation failed"
        } else {
            "remote Code Mode cancellation failed"
        };
        for (session, host) in self.remote() {
            let result = match (turn_only, &mut observer) {
                (true, None) => host.cancel_turn(&session).await,
                (true, Some(obs)) => host.cancel_turn_with_updates(&session, &mut **obs).await,
                (false, None) => host.cancel(&session).await,
                (false, Some(obs)) => host.cancel_with_updates(&session, &mut **obs).await,
            };
            if let Err(error) = result {
                nanocode_trace::warn!(target: "nanocode_code_mode", %error, "{message}");
            }
        }
        if let Some(executors) = &self.executors {
            for session in self.sessions() {
                executors.settle_cells(&session);
            }
        }
    }
}

pub(super) fn record_tool_content(span: &nanocode_trace::Span, kind: &'static str, content: &str) {
    span.in_scope(|| {
        info!(
            target: "nanocode_code_mode",
            content_kind = kind,
            content,
            "tool content"
        );
    });
}

pub(super) struct OpenToolSpan {
    pub(super) span: nanocode_trace::Span,
    opened_at: std::time::Instant,
    trace_content: bool,
    finished: bool,
}

impl OpenToolSpan {
    pub(super) fn open(
        name: &str,
        context: ToolContext<'_>,
        arguments_bytes: usize,
        arguments_kind: &'static str,
        arguments_count: usize,
        argument_keys: &str,
        arguments_content: Option<&str>,
        trace_content: bool,
    ) -> Self {
        let span = info_span!(
            target: "nanocode_code_mode",
            "tool.execute",
            otel.kind = "internal",
            otel.status_code = nanocode_trace::field::Empty,
            tool.name = name,
            session.id = context.session_id(),
            tool.call_id = context.call_id(),
            tool.arguments.bytes = arguments_bytes,
            tool.arguments.kind = arguments_kind,
            tool.arguments.count = arguments_count,
            tool.arguments.keys = argument_keys,
            tool.admission = nanocode_trace::field::Empty,
            tool.admission.wait_ns = nanocode_trace::field::Empty,
            tool.hand = nanocode_trace::field::Empty,
            process.exit.code = nanocode_trace::field::Empty,
            process.running = nanocode_trace::field::Empty,
            process.wall_time_ms = nanocode_trace::field::Empty,
            shell.session.id = nanocode_trace::field::Empty,
            tool.output.bytes = nanocode_trace::field::Empty,
            tool.output.original_tokens = nanocode_trace::field::Empty,
            status = nanocode_trace::field::Empty,
            duration_ns = nanocode_trace::field::Empty,
        );
        if let Some(content) = arguments_content {
            record_tool_content(&span, "tool.arguments", content);
        }
        Self {
            span,
            opened_at: nanocode_platform::now(),
            trace_content,
            finished: false,
        }
    }

    pub(super) async fn run_guarded(
        self,
        dispatch: impl std::future::Future<Output = ToolOutput>,
        transform: impl FnOnce(ToolOutput) -> ToolOutput,
    ) -> ToolOutput {
        let started_at = nanocode_platform::now();
        let execution = match AssertUnwindSafe(dispatch.instrument(self.span.clone()))
            .catch_unwind()
            .await
        {
            Ok(execution) => execution,
            Err(payload) => {
                record_tool_content(&self.span, "tool.panic", &crate::panic_message(payload));
                nanocode_code_mode::embedded::tool_panicked()
            }
        };
        let execution = transform(execution);
        self.finish_traced(started_at, &execution);
        execution
    }

    pub(super) fn finish_traced(self, started_at: std::time::Instant, execution: &ToolOutput) {
        let output_content = self
            .trace_content
            .then(|| serde_json::to_string(&execution.output).ok())
            .flatten();
        self.finish(started_at, execution, output_content.as_deref());
    }

    pub(super) fn finish(
        mut self,
        started_at: std::time::Instant,
        execution: &ToolOutput,
        output_content: Option<&str>,
    ) {
        if let Some(output_content) = output_content {
            record_tool_content(&self.span, "tool.output", output_content);
            self.span.record("tool.output.bytes", output_content.len());
        }
        self.span.record(
            "status",
            if execution.success {
                "completed"
            } else {
                "failed"
            },
        );
        self.span.record(
            "otel.status_code",
            if execution.success { "OK" } else { "ERROR" },
        );
        self.span.record(
            "duration_ns",
            u64::try_from(nanocode_platform::elapsed(started_at).as_nanos()).unwrap_or(u64::MAX),
        );
        if let Some(process) = execution.process_trace() {
            if let Some(exit_code) = process.exit_code {
                self.span.record("process.exit.code", exit_code);
            }
            self.span
                .record("process.running", process.session_id.is_some());
            self.span
                .record("process.wall_time_ms", process.wall_time_seconds * 1_000.0);
            if let Some(session_id) = process.session_id {
                self.span.record("shell.session.id", session_id);
            }
            self.span.record("tool.output.bytes", process.output_bytes);
            if let Some(original_token_count) = process.original_token_count {
                self.span
                    .record("tool.output.original_tokens", original_token_count);
            }
        }
        self.finished = true;
    }

    pub(super) fn refuse(self, execution: ToolOutput) -> ToolOutput {
        let opened_at = self.opened_at;
        self.finish(opened_at, &execution, None);
        execution
    }
}

impl Drop for OpenToolSpan {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        self.span.record("status", "cancelled");
        self.span.record("otel.status_code", "ERROR");
        self.span.record(
            "duration_ns",
            u64::try_from(nanocode_platform::elapsed(self.opened_at).as_nanos())
                .unwrap_or(u64::MAX),
        );
    }
}
