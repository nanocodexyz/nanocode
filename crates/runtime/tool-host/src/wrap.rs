use std::{sync::Arc, time::Duration};

use nanocode_tool_contracts::ToolSettings;
use nanocode_tools::{
    RunningTask, Tool, ToolContext, ToolDefinition, ToolError, ToolInput, ToolOutput, ToolResult,
};
use serde::Serialize;

use crate::{
    TextPins,
    embedded::{CodeModeObserver, CodeModeUpdate, HostFuture},
    hold::Holds,
};

pub(crate) struct IgnoreUpdates;

impl CodeModeObserver for IgnoreUpdates {
    fn update(&mut self, _update: CodeModeUpdate<'_>) {}
}

pub(crate) fn order_model_specs(
    mut direct: Vec<ToolDefinition>,
    mut code: Vec<ToolDefinition>,
    prefer_direct: bool,
) -> Vec<ToolDefinition> {
    if prefer_direct {
        direct.append(&mut code);
        direct
    } else {
        code.append(&mut direct);
        code
    }
}

pub(crate) fn sort_direct_definitions(definitions: Vec<ToolDefinition>) -> Vec<ToolDefinition> {
    if crate::sim::mutated(crate::sim::Mutation::DirectToolsUnsorted) {
        return definitions;
    }
    let (mut tool_search, mut regular): (Vec<_>, Vec<_>) = definitions
        .into_iter()
        .partition(|definition| matches!(definition, ToolDefinition::ToolSearch { .. }));
    crate::code_mode_order::sort_definitions(&mut regular);
    crate::code_mode_order::sort_definitions(&mut tool_search);
    regular.append(&mut tool_search);
    regular
}

pub(crate) const fn stamp_context<'call>(
    settings: ToolSettings,
    context: ToolContext<'call>,
) -> ToolContext<'call> {
    if settings.is_default() {
        context
    } else {
        context.with_tool_settings(settings)
    }
}

#[cfg(not(target_family = "wasm"))]
use crate::embedded::OwnedToolContext;

#[cfg(not(target_family = "wasm"))]
pub(crate) const fn stamp_owned_context(
    settings: ToolSettings,
    context: OwnedToolContext,
) -> OwnedToolContext {
    if settings.is_default() {
        context
    } else {
        context.with_tool_settings(settings)
    }
}

pub(crate) fn finalize_resumable_specs(
    mut exec: ToolDefinition,
    exec_yield: Option<Duration>,
    cell_yield: Option<Duration>,
    output_budget: Option<usize>,
    text_pins: Option<&Arc<dyn TextPins>>,
    contract: &impl Serialize,
    prefer_direct: bool,
) -> Vec<ToolDefinition> {
    if let Some(after) = exec_yield {
        exec = crate::code_mode_spec::exec_spec_yielding(exec, after);
    }
    if let Some(tokens) = output_budget {
        exec = crate::code_mode_spec::exec_spec_budgeted(exec, tokens);
    }
    let mut specs = vec![
        exec,
        crate::code_mode_spec::wait_spec_with(
            cell_yield.unwrap_or(crate::code_mode_spec::DEFAULT_YIELD),
            output_budget,
        ),
    ];
    if let Some(pins) = text_pins {
        crate::pins::pin_code_mode(pins.as_ref(), &mut specs, contract, prefer_direct);
    }
    specs
}

pub(crate) fn hand_input(name: &str, input: ToolInput) -> Result<serde_json::Value, ToolOutput> {
    match input {
        ToolInput::Freeform(input) => Ok(serde_json::Value::String(input)),
        input => serde_json::from_str(input.function_str().unwrap_or_default()).map_err(|error| {
            ToolOutput::error(format!(
                "failed to decode {name} arguments: {error}; nothing was dispatched"
            ))
        }),
    }
}

enum ToolLayer {
    Described(Arc<str>),
    Holding {
        holds: Holds,
        name: Arc<str>,
    },
    #[cfg(not(target_family = "wasm"))]
    Unescalated,
}

pub(crate) struct LayeredTool {
    inner: Arc<dyn Tool>,
    layer: ToolLayer,
}

impl LayeredTool {
    pub(crate) fn described(inner: Arc<dyn Tool>, description: Arc<str>) -> Arc<dyn Tool> {
        Arc::new(Self {
            inner,
            layer: ToolLayer::Described(description),
        })
    }

    pub(crate) fn holding(holds: Holds, inner: Arc<dyn Tool>) -> Arc<dyn Tool> {
        let name = Arc::from(inner.definition().name());
        Arc::new(Self {
            inner,
            layer: ToolLayer::Holding { holds, name },
        })
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn unescalated(inner: Arc<dyn Tool>) -> Arc<dyn Tool> {
        Arc::new(Self {
            inner,
            layer: ToolLayer::Unescalated,
        })
    }
}

impl Tool for LayeredTool {
    fn definition(&self) -> ToolDefinition {
        match &self.layer {
            ToolLayer::Described(description) => self
                .inner
                .definition()
                .with_description(Arc::clone(description)),
            ToolLayer::Holding { .. } => self.inner.definition(),
            #[cfg(not(target_family = "wasm"))]
            ToolLayer::Unescalated => {
                crate::escalation::without_escalation(self.inner.definition())
            }
        }
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        self.inner.supports_parallel_tool_calls()
    }

    fn running_tasks(&self) -> Vec<RunningTask> {
        self.inner.running_tasks()
    }

    fn background_tasks(&self) -> Vec<RunningTask> {
        self.inner.background_tasks()
    }

    fn end_turn<'a, 'b, 'c, 'd, 'r>(
        &'a self,
        session_id: &'b str,
        turn_id: &'c str,
        hook_event_name: &'d str,
    ) -> HostFuture<'r, Result<(), ToolError>>
    where
        'a: 'r,
        'b: 'r,
        'c: 'r,
        'd: 'r,
        Self: 'r,
    {
        self.inner.end_turn(session_id, turn_id, hook_event_name)
    }

    fn execute<'a, 'b, 'r>(
        &'a self,
        input: ToolInput,
        context: ToolContext<'b>,
    ) -> HostFuture<'r, ToolResult>
    where
        'a: 'r,
        'b: 'r,
        Self: 'r,
    {
        match &self.layer {
            ToolLayer::Described(_) => self.inner.execute(input, context),
            ToolLayer::Holding { holds, name } => {
                Box::pin(holds.execute_tool(name, &self.inner, input, context))
            }
            #[cfg(not(target_family = "wasm"))]
            ToolLayer::Unescalated => self
                .inner
                .execute(crate::escalation::strip_input(input), context),
        }
    }

    fn recover<'a, 'b, 'r>(
        &'a self,
        input: ToolInput,
        context: ToolContext<'b>,
    ) -> Option<HostFuture<'r, Option<ToolOutput>>>
    where
        'a: 'r,
        'b: 'r,
        Self: 'r,
    {
        match &self.layer {
            ToolLayer::Holding { .. } => self.inner.recover(input, context),
            _ => None,
        }
    }
}

#[cfg(not(target_family = "wasm"))]
mod provider {
    use std::sync::Arc;

    use nanocode_tool_provider::{DynamicToolProvider, SessionEnvironment, ToolExposure};
    use nanocode_tools::{Tool, ToolContext, ToolDefinition, ToolOutput};
    use serde_json::Value;

    use crate::{embedded::HostFuture, hold::Holds, selection::ProviderGate};

    enum ProviderMode {
        Gated(ProviderGate),
        Held(Holds),
    }

    pub(crate) struct WrappedProvider {
        inner: Arc<dyn DynamicToolProvider>,
        mode: ProviderMode,
    }

    impl WrappedProvider {
        pub(crate) fn gated(
            inner: Arc<dyn DynamicToolProvider>,
            gate: ProviderGate,
        ) -> Arc<dyn DynamicToolProvider> {
            Arc::new(Self {
                inner,
                mode: ProviderMode::Gated(gate),
            })
        }

        pub(crate) fn held(
            holds: Holds,
            inner: Arc<dyn DynamicToolProvider>,
        ) -> Arc<dyn DynamicToolProvider> {
            Arc::new(Self {
                inner,
                mode: ProviderMode::Held(holds),
            })
        }
    }

    impl DynamicToolProvider for WrappedProvider {
        fn start(&self) {
            self.inner.start();
        }

        fn bind_session(&self, session: &SessionEnvironment) {
            self.inner.bind_session(session);
        }

        fn direct_tools(&self) -> Vec<Arc<dyn Tool>> {
            self.inner.direct_tools()
        }

        fn direct_tools_for_exposure(&self, exposure: ToolExposure) -> Vec<Arc<dyn Tool>> {
            self.inner.direct_tools_for_exposure(exposure)
        }

        fn available_definitions(&self) -> Vec<ToolDefinition> {
            self.inner.available_definitions()
        }

        fn model_catalog_visible(&self) -> bool {
            self.inner.model_catalog_visible()
        }

        fn catalog_revision(&self) -> Option<u64> {
            self.inner.catalog_revision()
        }

        fn code_mode_tool_summaries(&self) -> Vec<(String, String)> {
            self.inner.code_mode_tool_summaries()
        }

        fn contains(&self, name: &str) -> bool {
            self.inner.contains(name)
        }

        fn supports_parallel_tool_calls(&self, name: &str) -> bool {
            self.inner.supports_parallel_tool_calls(name)
        }

        fn resolve<'a, 'b, 'r>(&'a self, name: &'b str) -> HostFuture<'r, bool>
        where
            'a: 'r,
            'b: 'r,
            Self: 'r,
        {
            self.inner.resolve(name)
        }

        fn execute<'a, 'b, 'c, 'r>(
            &'a self,
            name: &'b str,
            input: Value,
            context: ToolContext<'c>,
        ) -> HostFuture<'r, Option<ToolOutput>>
        where
            'a: 'r,
            'b: 'r,
            'c: 'r,
            Self: 'r,
        {
            match &self.mode {
                ProviderMode::Gated(gate) => Box::pin(async move {
                    let call_id = context.call_id().to_owned();
                    gate(name, &call_id, self.inner.execute(name, input, context)).await
                }),
                ProviderMode::Held(holds) => {
                    Box::pin(holds.execute_provider(&self.inner, name, input, context))
                }
            }
        }

        fn resumes(&self, name: &str) -> bool {
            self.inner.resumes(name)
        }

        fn recover<'a, 'b, 'c, 'r>(
            &'a self,
            name: &'b str,
            input: Value,
            context: ToolContext<'c>,
        ) -> HostFuture<'r, Option<ToolOutput>>
        where
            'a: 'r,
            'b: 'r,
            'c: 'r,
            Self: 'r,
        {
            match &self.mode {
                ProviderMode::Gated(gate) => Box::pin(async move {
                    let call_id = context.call_id().to_owned();
                    gate(name, &call_id, self.inner.recover(name, input, context)).await
                }),
                ProviderMode::Held(_) => self.inner.recover(name, input, context),
            }
        }
    }
}

#[cfg(not(target_family = "wasm"))]
pub(crate) use provider::WrappedProvider;
