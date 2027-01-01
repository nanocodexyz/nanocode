use std::sync::{LazyLock, OnceLock, Weak};

use nanocode_code_mode::{
    CodeModeToolObservation, CodeModeToolset,
    embedded::{COPY_HOST_TOOL, declares_hand, take_hand, tool_not_available},
    remote::{HandAuthorizer, HandCallDecision, parse_copy_request},
};
use nanocode_sync::Atom;

use super::{execution::OpenToolSpan, *};
use crate::{
    CodeModeToolPolicy,
    attachment::{ProcessRouteStore, RemoteRoute, RunnerRouting},
    embedded::{HandCalls, HostFuture},
};

struct WeakPool<T>(LazyLock<Atom<Vec<Weak<T>>>>);

impl<T> WeakPool<T> {
    const fn new() -> Self {
        Self(LazyLock::new(Atom::default))
    }

    fn get_or_insert(&self, matches: impl Fn(&T) -> bool, build: impl FnOnce() -> T) -> Arc<T> {
        if let Some(found) = self.0.read(|live| {
            live.iter()
                .filter_map(Weak::upgrade)
                .find(|item| matches(item))
        }) {
            return found;
        }
        let entry = Arc::new(build());
        let weak = Arc::downgrade(&entry);
        self.0.update(|live| {
            live.retain(|item| item.strong_count() > 0);
            live.push(Weak::clone(&weak));
        });
        entry
    }
}

pub struct RoutingCatalog<'a> {
    registry: &'a mut ToolRegistry,
}

impl RoutingCatalog<'_> {
    pub fn add(&mut self, tool: Arc<dyn Tool>, exposure: ToolExposure) {
        self.registry.extend([(tool, exposure)]);
    }

    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.registry.by_name.contains_key(name)
    }

    #[must_use]
    pub fn names(&self) -> HashSet<Box<str>> {
        self.registry.by_name.keys().cloned().collect()
    }

    #[must_use]
    pub fn providers(&self) -> &[Arc<dyn DynamicToolProvider>] {
        &self.registry.providers
    }

    pub fn wrap(
        &mut self,
        mut wrap: impl FnMut(&Arc<dyn Tool>, &ToolDefinition) -> Option<Arc<dyn Tool>>,
    ) {
        let registry = &mut *self.registry;
        for (index, tool) in registry.ordered.iter_mut().enumerate() {
            if let Some(wrapped) = wrap(tool, &registry.definitions[index]) {
                *tool = wrapped;
                registry.definitions[index] = tool.definition();
                registry.catalog = OnceLock::new();
            }
        }
    }

    #[must_use]
    pub fn policies(&self) -> &[Arc<dyn CodeModeToolPolicy>] {
        &self.registry.policies
    }

    pub fn add_policy(&mut self, policy: Arc<dyn CodeModeToolPolicy>) {
        self.registry.add_policy(policy);
    }

    pub fn insert_provider_first(&mut self, provider: Arc<dyn DynamicToolProvider>) {
        self.registry.providers.insert(0, provider);
    }
}

#[derive(Clone)]
pub(crate) struct ToolRegistry {
    ordered: Vec<Arc<dyn Tool>>,
    definitions: Vec<ToolDefinition>,
    exposures: Vec<ToolExposure>,
    by_name: HashMap<Box<str>, usize>,
    pub(super) providers: Vec<Arc<dyn DynamicToolProvider>>,
    pub(super) policies: Vec<Arc<dyn CodeModeToolPolicy>>,
    pub(super) hand_calls: Option<Arc<dyn HandCalls>>,
    pub(super) hand_authorizer: Option<Arc<dyn HandAuthorizer>>,
    nested_gate: Arc<super::admission::AdmissionGate>,
    excluded_code_tools: HashSet<String>,
    held: Arc<HeldMetadata>,
    catalog: OnceLock<Arc<Catalog>>,
}

#[derive(Default)]
pub(super) struct HeldMetadata {
    nested: Atom<Option<Arc<NestedMetadata>>>,
    catalog: Atom<Option<Arc<[Arc<Value>]>>>,
}

impl HeldMetadata {
    pub(super) fn release(&self) {
        self.nested.set(None);
        self.catalog.set(None);
    }

    pub(super) fn holds(&self) -> bool {
        self.nested.read(Option::is_some) || self.catalog.read(Option::is_some)
    }
}

pub(super) struct Catalog {
    definitions: Vec<ToolDefinition>,
    exposures: Vec<ToolExposure>,
    excluded: HashSet<String>,
    pub(super) registered: Vec<ToolDefinition>,
    pub(super) ordered: Vec<ToolDefinition>,
    pub(super) names: HashSet<String>,
    normalized: HashSet<String>,
    nested: Vec<ToolDefinition>,
    metadata: Atom<Option<Weak<[Arc<Value>]>>>,
}

impl Catalog {
    fn of(
        definitions: &[ToolDefinition],
        exposures: &[ToolExposure],
        excluded: &HashSet<String>,
    ) -> Arc<Self> {
        static LIVE: WeakPool<Catalog> = WeakPool::new();
        LIVE.get_or_insert(
            |catalog| {
                catalog.definitions == definitions
                    && catalog.exposures == exposures
                    && catalog.excluded == *excluded
            },
            || {
                let offered = || {
                    definitions
                        .iter()
                        .zip(exposures)
                        .filter(|(definition, exposure)| {
                            exposure.is_available_in_code_mode()
                                && !excluded.contains(definition.name())
                        })
                        .map(|(definition, _)| nested_definition(definition.clone()))
                };
                let registered = first_normalized_definitions(offered());
                let mut ordered = registered.clone();
                let mut nested = first_normalized_definitions(
                    offered().filter(|definition| !host_owned_name(definition.name())),
                );
                if !crate::sim::mutated(crate::sim::Mutation::NestedToolsUnsorted) {
                    crate::code_mode_order::sort_definitions(&mut ordered);
                    crate::code_mode_order::sort_definitions(&mut nested);
                }
                Self {
                    definitions: definitions.to_vec(),
                    exposures: exposures.to_vec(),
                    excluded: excluded.clone(),
                    names: registered
                        .iter()
                        .map(|definition| definition.name().to_owned())
                        .collect(),
                    normalized: registered
                        .iter()
                        .map(|definition| {
                            crate::selection::normalize_public_tool_name(definition.name())
                        })
                        .collect(),
                    nested,
                    registered,
                    ordered,
                    metadata: Atom::new(None),
                }
            },
        )
    }

    fn metadata(&self) -> Arc<[Arc<Value>]> {
        if let Some(metadata) = self
            .metadata
            .read(|metadata| metadata.as_ref().and_then(Weak::upgrade))
        {
            return metadata;
        }
        let metadata = nanocode_code_mode::shared_tool_metadata(
            self.nested
                .iter()
                .map(|definition| definition_metadata(definition.name(), definition)),
        );
        self.metadata.set(Some(Arc::downgrade(&metadata)));
        metadata
    }

    fn holds_metadata(&self) -> bool {
        self.metadata.read(|metadata| {
            metadata
                .as_ref()
                .is_some_and(|metadata| metadata.strong_count() > 0)
        })
    }
}

struct NestedMetadata {
    definitions: Vec<ToolDefinition>,
    metadata: Arc<[Arc<Value>]>,
}

impl NestedMetadata {
    fn offers(&self, definitions: &[ToolDefinition]) -> bool {
        self.definitions.len() == definitions.len()
            && self
                .definitions
                .iter()
                .zip(definitions)
                .all(|(built, current)| same_metadata(built, current))
    }
}

impl ToolRegistry {
    pub(crate) fn contains(&self, name: &str) -> bool {
        self.get(name).is_some()
            || (!host_owned_name(name)
                && self
                    .providers
                    .iter()
                    .any(|provider| provider.contains(name)))
    }

    pub(crate) fn supports_parallel_tool_calls(&self, name: &str) -> bool {
        if let Some((handler, _)) = self.get(name) {
            return handler.supports_parallel_tool_calls();
        }
        self.providers
            .iter()
            .find(|provider| provider.contains(name))
            .is_some_and(|provider| provider.supports_parallel_tool_calls(name))
    }

    pub(super) async fn execute_direct(
        &self,
        name: &str,
        input: ToolInput,
        context: ToolContext<'_>,
    ) -> ToolOutput {
        let trace_content = nanocode_trace::enabled!(
            target: "nanocode_code_mode",
            nanocode_trace::Level::INFO
        );
        let (arguments_kind, arguments) = match &input {
            ToolInput::Function(arguments) => ("function", arguments.get()),
            ToolInput::SharedFunction(arguments) => ("function", arguments.get()),
            ToolInput::Freeform(arguments) => ("freeform", arguments.as_str()),
        };
        let open = OpenToolSpan::open(
            name,
            context,
            arguments.len(),
            arguments_kind,
            1,
            "",
            trace_content.then_some(arguments),
            trace_content,
        );
        open.run_guarded(
            async {
                if let Some((handler, _)) = self.get(name) {
                    return handler
                        .execute(input, context)
                        .await
                        .unwrap_or_else(|error| ToolOutput::error(error.to_string()));
                }
                let provider_input = match input {
                    ToolInput::Function(_) | ToolInput::SharedFunction(_) => {
                        match serde_json::from_str::<Value>(
                            input.function_str().unwrap_or_default(),
                        ) {
                            Ok(arguments) => arguments,
                            Err(error) => {
                                return ToolOutput::error(format!(
                                    "failed to decode {name} arguments: {error}"
                                ));
                            }
                        }
                    }
                    ToolInput::Freeform(_) => {
                        return ToolOutput::error(format!(
                            "dynamic tool {name} requires object arguments"
                        ));
                    }
                };
                if !host_owned_name(name)
                    && let Some(provider) = self
                        .providers
                        .iter()
                        .find(|provider| provider.contains(name))
                    && let Some(execution) = provider.execute(name, provider_input, context).await
                {
                    return execution;
                }
                ToolOutput::error(format!("unsupported tool call: {name}"))
            },
            |execution| execution,
        )
        .await
    }

    pub(crate) async fn execute_nested(
        &self,
        name: &str,
        input: Value,
        context: ToolContext<'_>,
    ) -> ToolOutput {
        let trace_content = nanocode_trace::enabled!(
            target: "nanocode_code_mode",
            nanocode_trace::Level::INFO
        );
        let arguments_content = trace_content
            .then(|| serde_json::to_string(&input).ok())
            .flatten();
        let arguments_kind = match &input {
            Value::Null => "null",
            Value::Bool(_) => "boolean",
            Value::Number(_) => "number",
            Value::String(_) => "string",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
        };
        let arguments_count = input.as_object().map_or_else(
            || input.as_array().map_or(1, Vec::len),
            serde_json::Map::len,
        );
        let argument_keys = trace_content
            .then(|| {
                input.as_object().map(|object| {
                    object
                        .keys()
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                        .join(",")
                })
            })
            .flatten()
            .unwrap_or_default();
        let open = OpenToolSpan::open(
            name,
            context,
            arguments_content.as_ref().map_or(0, String::len),
            arguments_kind,
            arguments_count,
            &argument_keys,
            arguments_content.as_deref(),
            trace_content,
        );
        if self.excluded_code_tools.contains(name) {
            return open.refuse(ToolOutput::error(format!(
                "hand tool `{name}` is not permitted for this session"
            )));
        }
        if !self.lists(name)
            && !self.routes_to_hand(&input)
            && !self.resolve(name).instrument(open.span.clone()).await
        {
            return open.refuse(tool_not_available(name));
        }
        let (input, hand) = match &self.hand_calls {
            Some(calls) => match take_hand(self.declares_hand(name), calls.auto(name), input) {
                Ok((input, hand)) => (
                    input,
                    hand.filter(|hand| !calls.here(hand)).zip(Some(calls)),
                ),
                Err(refused) => return open.refuse(refused),
            },
            None => (input, None),
        };
        if let Some((hand, calls)) = hand {
            open.span.record("tool.hand", hand.as_str());
            if let Some(authorizer) = &self.hand_authorizer
                && let HandCallDecision::Refuse(refusal) = authorizer
                    .authorize_call(context.session_id(), &hand, name, &input)
                    .instrument(open.span.clone())
                    .await
            {
                return open.refuse(ToolOutput::error(refusal));
            }
            let started_at = nanocode_platform::now();
            let execution = calls
                .call(&hand, name, input, context)
                .instrument(open.span.clone())
                .await;
            open.finish_traced(started_at, &execution);
            return execution;
        }
        let origin = context.call_id().rsplit_once('/').map(|(origin, _)| origin);
        let (_admissions, written) = self
            .nested_gate
            .admit_paths(&self.policies, name, &input, origin, &open.span)
            .await;
        open.run_guarded(
            self.execute_nested_inner(name, input, context),
            |execution| with_written(execution, written),
        )
        .await
    }

    async fn execute_nested_inner(
        &self,
        name: &str,
        input: Value,
        context: ToolContext<'_>,
    ) -> ToolOutput {
        if host_owned_name(name) {
            return tool_not_available(name);
        }
        if self
            .by_name
            .get(name)
            .is_some_and(|index| !self.exposures[*index].is_available_in_code_mode())
        {
            return ToolOutput::error(format!("unsupported nested tool call: {name}"));
        }
        let Some((handler, definition)) = self.get(name) else {
            let Some(provider) = self.provider_of(name) else {
                return tool_not_available(name);
            };
            return provider
                .execute(name, input, context)
                .await
                .unwrap_or_else(|| {
                    ToolOutput::error(format!("unsupported nested tool call: {name}"))
                });
        };
        let input = match nested_input(definition, name, &input) {
            Ok(input) => input,
            Err(refused) => return refused,
        };
        handler
            .execute(input, context)
            .await
            .unwrap_or_else(|error| ToolOutput::error(error.to_string()))
    }

    pub(crate) fn workspace_tool(&self, name: &str) -> bool {
        self.policies
            .iter()
            .any(|policy| policy.workspace_routing(name).is_some())
    }

    pub(crate) fn callback_tools(&self, remote: &HashSet<String>) -> Vec<Arc<dyn Tool>> {
        self.ordered
            .iter()
            .zip(&self.definitions)
            .zip(&self.exposures)
            .filter(|((_, definition), exposure)| {
                let name = definition.name();
                exposure.is_available_in_code_mode()
                    && matches!(
                        definition,
                        ToolDefinition::Function { .. } | ToolDefinition::Custom { .. }
                    )
                    && !host_owned_name(name)
                    && !remote.contains(name)
                    && !self.workspace_tool(name)
            })
            .map(|((tool, _), _)| Arc::clone(tool))
            .collect()
    }

    pub(super) fn catalog(&self) -> &Arc<Catalog> {
        self.catalog.get_or_init(|| {
            let definitions: Vec<_> = self
                .definitions
                .iter()
                .map(|definition| {
                    crate::policy::code_mode_definition(&self.policies, definition.clone())
                })
                .collect();
            Catalog::of(&definitions, &self.exposures, &self.excluded_code_tools)
        })
    }

    pub(super) fn hold(&mut self, holds: &crate::hold::Holds) {
        for tool in &mut self.ordered {
            *tool = holds.wrap(Arc::clone(tool));
        }
        for provider in &mut self.providers {
            *provider = holds.wrap_provider(Arc::clone(provider));
        }
    }

    pub(super) fn without_escalation(&mut self) {
        for (tool, definition) in self.ordered.iter_mut().zip(&mut self.definitions) {
            *tool = crate::escalation::wrap(Arc::clone(tool));
            *definition = tool.definition();
        }
        self.catalog = OnceLock::new();
    }

    pub(super) fn add_policy(&mut self, policy: Arc<dyn CodeModeToolPolicy>) {
        self.policies.push(policy);
        self.catalog = OnceLock::new();
    }

    pub(super) fn exclude_code_tools(&mut self, excluded: &HashSet<String>) {
        self.excluded_code_tools.clone_from(excluded);
        self.catalog = OnceLock::new();
    }

    pub(crate) fn shared_nested_tool_metadata(&self) -> Arc<[Arc<Value>]> {
        let provided: Vec<_> = self
            .providers
            .iter()
            .flat_map(|provider| provider.available_definitions())
            .collect();
        if provided.is_empty() {
            let metadata = self.catalog().metadata();
            if !self.held.catalog.read(|held| {
                held.as_ref()
                    .is_some_and(|held| Arc::ptr_eq(held, &metadata))
            }) {
                self.held.catalog.set(Some(Arc::clone(&metadata)));
            }
            return metadata;
        }
        let definitions = self.code_mode_definitions_with(provided);
        if let Some(metadata) = self.held.nested.read(|cached| {
            cached
                .as_ref()
                .filter(|cached| cached.offers(&definitions))
                .map(|cached| Arc::clone(&cached.metadata))
        }) {
            return metadata;
        }
        static LIVE: WeakPool<NestedMetadata> = WeakPool::new();
        let entry = LIVE.get_or_insert(
            |entry| entry.offers(&definitions),
            || {
                let metadata = nanocode_code_mode::shared_tool_metadata(
                    definitions
                        .iter()
                        .map(|definition| definition_metadata(definition.name(), definition)),
                );
                NestedMetadata {
                    definitions: definitions.clone(),
                    metadata,
                }
            },
        );
        let metadata = Arc::clone(&entry.metadata);
        self.held.nested.set(Some(entry));
        metadata
    }

    pub(super) fn held_metadata(&self) -> Arc<HeldMetadata> {
        Arc::clone(&self.held)
    }

    pub(super) fn holds_nested_metadata(&self) -> bool {
        self.held.holds()
            || self
                .catalog
                .get()
                .is_some_and(|catalog| catalog.holds_metadata())
    }

    pub(super) fn from_ordered(ordered: Vec<Arc<dyn Tool>>) -> Self {
        let definitions: Vec<_> = ordered.iter().map(|tool| tool.definition()).collect();
        let by_name = definitions
            .iter()
            .enumerate()
            .map(|(index, definition)| (definition.name().into(), index))
            .collect();
        Self {
            exposures: vec![ToolExposure::CodeModeOnly; definitions.len()],
            ordered,
            definitions,
            by_name,
            providers: Vec::new(),
            policies: Vec::new(),
            hand_calls: None,
            hand_authorizer: None,
            nested_gate: Arc::default(),
            excluded_code_tools: HashSet::new(),
            held: Arc::default(),
            catalog: OnceLock::new(),
        }
    }

    pub(super) fn route_workspaces(
        &mut self,
        routes: &[RemoteRoute],
        store: Option<Arc<dyn ProcessRouteStore>>,
        pool: Option<&RunnerRouting>,
    ) {
        let router = match (pool, routes.first()) {
            (Some(pool), _) => Arc::clone(pool.router()),
            (None, Some(route)) => route.tools.router(),
            (None, None) => return,
        };
        router.route(&mut RoutingCatalog { registry: self }, routes, store, pool);
    }

    pub(super) fn set_all_exposures(&mut self, exposure: ToolExposure) {
        self.exposures.fill(exposure);
        self.catalog = OnceLock::new();
    }

    pub(super) fn also_direct(&mut self, names: &[String]) {
        for name in names {
            if let Some(&index) = self.by_name.get(name.as_str())
                && self.exposures[index] == ToolExposure::CodeModeOnly
            {
                self.exposures[index] = ToolExposure::DirectAndCodeMode;
                self.catalog = OnceLock::new();
            }
        }
    }

    pub(super) fn extend(
        &mut self,
        tools: impl IntoIterator<Item = (Arc<dyn Tool>, ToolExposure)>,
    ) {
        for (tool, exposure) in tools {
            let definition = tool.definition();
            if self.by_name.contains_key(definition.name()) {
                nanocode_trace::warn!(
                    tool_name = definition.name(),
                    "skipping duplicate tool that is already registered"
                );
                continue;
            }
            let index = self.ordered.len();
            self.by_name.insert(definition.name().into(), index);
            self.definitions.push(definition);
            self.exposures.push(exposure);
            self.ordered.push(tool);
            self.catalog = OnceLock::new();
        }
    }

    fn declares_hand(&self, name: &str) -> bool {
        match self.get(name) {
            Some((_, definition)) => declares_hand(definition),
            None => self.providers.iter().any(|provider| {
                provider
                    .available_definitions()
                    .iter()
                    .any(|definition| definition.name() == name && declares_hand(definition))
            }),
        }
    }

    fn provider_of(&self, name: &str) -> Option<&Arc<dyn DynamicToolProvider>> {
        self.providers.iter().find(|provider| {
            provider
                .available_definitions()
                .iter()
                .any(|definition| definition.name() == name)
        })
    }

    fn lists(&self, name: &str) -> bool {
        self.by_name.contains_key(name) || self.provider_of(name).is_some()
    }

    fn routes_to_hand(&self, input: &Value) -> bool {
        self.hand_calls.as_ref().is_some_and(|calls| {
            input
                .get("hand")
                .and_then(Value::as_str)
                .is_some_and(|hand| !calls.here(hand))
        })
    }

    async fn resolve(&self, name: &str) -> bool {
        for provider in &self.providers {
            if provider.resolve(name).await {
                break;
            }
        }
        self.provider_of(name).is_some()
    }

    fn get(&self, name: &str) -> Option<(&Arc<dyn Tool>, &ToolDefinition)> {
        let index = *self.by_name.get(name)?;
        Some((self.ordered.get(index)?, self.definitions.get(index)?))
    }

    pub(crate) fn definitions(&self) -> &[ToolDefinition] {
        &self.definitions
    }

    pub(crate) fn direct_definitions(&self) -> impl Iterator<Item = &ToolDefinition> {
        self.definitions
            .iter()
            .zip(&self.exposures)
            .filter_map(|(definition, exposure)| exposure.is_direct().then_some(definition))
    }

    pub(crate) fn code_mode_tool_names(&self) -> Vec<(String, String)> {
        let mut names: Vec<_> = first_normalized_definitions(
            self.catalog().registered.iter().cloned().chain(
                self.providers
                    .iter()
                    .filter(|provider| provider.model_catalog_visible())
                    .flat_map(|provider| provider.available_definitions())
                    .filter(|definition| !self.excluded_code_tools.contains(definition.name())),
            ),
        )
        .into_iter()
        .map(|definition| {
            (
                crate::selection::normalize_public_tool_name(definition.name()),
                definition.name().to_owned(),
            )
        })
        .collect();
        names.sort();
        names
    }

    pub(crate) fn registered_code_mode_definitions(&self) -> Vec<ToolDefinition> {
        self.catalog().registered.clone()
    }

    pub(crate) fn code_mode_tool_summaries(&self) -> Vec<(String, String)> {
        let registered = &self.catalog().normalized;
        let mut seen = HashSet::new();
        let mut summaries: Vec<_> = self
            .providers
            .iter()
            .flat_map(|provider| provider.code_mode_tool_summaries())
            .filter_map(|(name, description)| {
                let normalized = crate::selection::normalize_public_tool_name(&name);
                (!host_owned_name(&name)
                    && !registered.contains(&normalized)
                    && seen.insert(normalized.clone()))
                .then_some((normalized, description))
            })
            .collect();
        summaries.sort_by(|left, right| left.0.cmp(&right.0));
        summaries
    }

    fn code_mode_definitions_with(&self, provided: Vec<ToolDefinition>) -> Vec<ToolDefinition> {
        let mut definitions = first_normalized_definitions(
            self.catalog().nested.iter().cloned().chain(
                provided
                    .into_iter()
                    .filter(|definition| {
                        !host_owned_name(definition.name())
                            && !self.excluded_code_tools.contains(definition.name())
                    })
                    .map(nested_definition)
                    .map(|definition| {
                        crate::policy::code_mode_definition(&self.policies, definition)
                    }),
            ),
        );
        if !crate::sim::mutated(crate::sim::Mutation::NestedToolsUnsorted) {
            crate::code_mode_order::sort_definitions(&mut definitions);
        }
        definitions
    }
}

fn first_normalized_definitions(
    definitions: impl IntoIterator<Item = ToolDefinition>,
) -> Vec<ToolDefinition> {
    let mut seen = HashMap::new();
    definitions
        .into_iter()
        .filter(|definition| {
            let normalized = crate::selection::normalize_public_tool_name(definition.name());
            match seen.get(&normalized) {
                None => {
                    seen.insert(normalized, definition.name().to_owned());
                    true
                }
                Some(first) => {
                    if first != definition.name() {
                        nanocode_trace::warn!(
                            tool_name = definition.name(),
                            code_mode_name = normalized,
                            "skipping tool with a duplicate normalized Code Mode name"
                        );
                    }
                    false
                }
            }
        })
        .collect()
}

fn definition_metadata(name: &str, definition: &ToolDefinition) -> Value {
    let kind = match definition {
        ToolDefinition::Function { .. } => "function",
        ToolDefinition::Namespace { .. } => "namespace",
        ToolDefinition::Custom { .. } => "freeform",
        ToolDefinition::ToolSearch { .. } => "tool_search",
        ToolDefinition::WebSearch { .. } => "web_search",
    };
    json!({
        "name": crate::selection::normalize_public_tool_name(name),
        "tool_name": name,
        "description": definition.description(),
        "kind": kind,
        "input_schema": definition.parameters().map(|schema| schema.as_value()),
        "output_schema": definition.output_schema().map(|schema| schema.as_value()),
    })
}

fn same_metadata(built: &ToolDefinition, current: &ToolDefinition) -> bool {
    fn same<T: PartialEq + ?Sized>(built: Option<&T>, current: Option<&T>) -> bool {
        match (built, current) {
            (Some(built), Some(current)) => std::ptr::eq(built, current) || built == current,
            (None, None) => true,
            _ => false,
        }
    }
    std::mem::discriminant(built) == std::mem::discriminant(current)
        && built.name() == current.name()
        && same(Some(built.description()), Some(current.description()))
        && same(built.parameters(), current.parameters())
        && same(built.output_schema(), current.output_schema())
}

fn nested_definition(definition: ToolDefinition) -> ToolDefinition {
    match definition {
        ToolDefinition::ToolSearch {
            description,
            parameters,
            ..
        } => ToolDefinition::function("tool_search", description, parameters),
        other => other,
    }
}

fn with_written(mut execution: ToolOutput, written: Vec<String>) -> ToolOutput {
    if written.is_empty()
        || crate::sim::mutated(crate::sim::Mutation::ForgetsWritten)
        || (!execution.success && !crate::sim::mutated(crate::sim::Mutation::WrittenOnFailure))
    {
        return execution;
    }
    let mut metadata = match execution
        .metadata
        .as_deref()
        .map(|raw| serde_json::from_str::<Value>(raw.get()))
    {
        None => serde_json::Map::new(),
        Some(Ok(Value::Object(fields))) => fields,
        Some(_) => return execution,
    };
    if metadata.contains_key("written") {
        return execution;
    }
    metadata.insert("written".into(), Value::from(written));
    if let Ok(raw) = to_raw_value(&metadata) {
        execution.metadata = Some(raw);
    }
    execution
}

fn nested_input(
    definition: &ToolDefinition,
    name: &str,
    input: &Value,
) -> std::result::Result<ToolInput, ToolOutput> {
    match definition {
        ToolDefinition::Function { .. } | ToolDefinition::ToolSearch { .. }
            if !input.is_object() =>
        {
            Err(ToolOutput::error(format!(
                "nested function tool {name} requires an object argument"
            )))
        }
        ToolDefinition::Function { .. } | ToolDefinition::ToolSearch { .. } => to_raw_value(input)
            .map(ToolInput::Function)
            .map_err(|error| ToolOutput::error(format!("failed to encode {name} input: {error}"))),
        ToolDefinition::Custom { .. } => match input {
            Value::String(text) => Some(text.as_str()),
            Value::Object(fields) if fields.len() == 1 => {
                fields.get("input").and_then(Value::as_str)
            }
            _ => None,
        }
        .map(|input| ToolInput::Freeform(input.to_owned()))
        .ok_or_else(|| {
            ToolOutput::error(format!(
                "nested freeform tool {name} requires a string argument or {{ input }}"
            ))
        }),
        ToolDefinition::WebSearch { .. } => Err(ToolOutput::error(
            "the Responses web_search tool runs on the provider and cannot execute as a nested Code Mode tool",
        )),
        ToolDefinition::Namespace { .. } => Err(ToolOutput::error(
            "Responses namespace definitions cannot execute as nested Code Mode tools",
        )),
    }
}

impl CodeModeToolset for ToolRegistry {
    fn nested_tool_metadata(&self) -> Vec<Value> {
        self.shared_nested_tool_metadata()
            .iter()
            .map(|tool| Value::clone(tool))
            .collect()
    }

    fn shared_nested_tool_metadata(&self) -> Arc<[Arc<Value>]> {
        Self::shared_nested_tool_metadata(self)
    }

    fn execute_nested<'a>(
        &'a self,
        name: &'a str,
        input: Value,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, ToolOutput> {
        Box::pin(Self::execute_nested(self, name, input, context))
    }

    fn execute_host_nested<'a>(
        &'a self,
        name: &'a str,
        input: Value,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, ToolOutput> {
        if name == COPY_HOST_TOOL {
            let calls = self.hand_calls.clone();
            return Box::pin(async move {
                let Some(calls) = calls else {
                    return ToolOutput::error("cross-hand copy is not available in this host");
                };
                let req = match parse_copy_request(input) {
                    Ok(req) => req,
                    Err(err) => return ToolOutput::error(err.to_string()),
                };
                calls
                    .copy(
                        req.from_hand.as_deref(),
                        &req.from_path,
                        req.to_hand.as_deref(),
                        &req.to_path,
                        context,
                    )
                    .await
            });
        }
        Box::pin(Self::execute_nested(self, name, input, context))
    }

    fn recover_nested<'a>(
        &'a self,
        name: &'a str,
        input: Value,
        context: ToolContext<'a>,
    ) -> Option<HostFuture<'a, Option<ToolOutput>>> {
        let input = match &self.hand_calls {
            Some(calls) => match take_hand(self.declares_hand(name), calls.auto(name), input) {
                Ok((_, Some(hand))) if !calls.here(&hand) => {
                    return Some(Box::pin(async move { calls.recover(&hand, context).await }));
                }
                Ok((input, _)) => input,
                Err(_) => return None,
            },
            None => input,
        };
        if host_owned_name(name) {
            return None;
        }
        if let Some((handler, definition)) = self.get(name) {
            return handler.recover(nested_input(definition, name, &input).ok()?, context);
        }
        if self.providers.is_empty() {
            return None;
        }
        Some(Box::pin(async move {
            if !self.resolve(name).await {
                return None;
            }
            let provider = self.provider_of(name)?;
            if !provider.resumes(name) {
                return None;
            }
            provider.recover(name, input, context).await
        }))
    }

    fn cell_observed(&self, origin_call_id: &str, observed: bool) {
        self.nested_gate.observed(origin_call_id, observed);
    }

    fn append_observation_content(
        &self,
        calls: &[CodeModeToolObservation<'_>],
        content: &mut Vec<crate::ToolOutputContent>,
    ) {
        for policy in &self.policies {
            policy.append_observation_content(calls, content);
        }
    }

    fn session_notices(&self, session_id: &str) -> Vec<String> {
        self.policies
            .iter()
            .flat_map(|policy| policy.session_notices(session_id))
            .collect()
    }

    fn session_busy(&self, session_id: &str) -> bool {
        self.policies
            .iter()
            .any(|policy| policy.session_busy(session_id))
    }

    fn running_output<'a>(&'a self, call_id: &'a str) -> HostFuture<'a, Option<String>> {
        Box::pin(async move {
            for policy in &self.policies {
                if let Some(output) = policy.running_output(call_id).await {
                    return Some(output);
                }
            }
            None
        })
    }

    fn returns_within(&self, name: &str, input: &Value) -> Option<std::time::Duration> {
        self.policies
            .iter()
            .find_map(|policy| policy.returns_within(name, input))
    }

    fn session_notice<'a>(&'a self, session_id: &'a str) -> HostFuture<'a, ()> {
        let waits: Vec<_> = self
            .policies
            .iter()
            .map(|policy| policy.session_notice(session_id))
            .collect();
        Box::pin(async move {
            if waits.is_empty() {
                std::future::pending::<()>().await;
            }
            nanocode_sync::future::select_all(waits).await;
        })
    }
}
