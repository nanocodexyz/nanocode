use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nanocode_sync::{Atom, FutureExt};
use serde_json::{Value, json, value::RawValue};

use super::{CellJournals, CodeModeExecution, CodeModeObserver, CodeModeRuntime, NoopObserver};
use crate::{
    CodeModeToolset, Tool, ToolContext, ToolDefinition, ToolOutput,
    code_mode_description::normalize_identifier,
    embedded::{
        CodeModeHost, CodeModeHostError, EmbeddedToolMode, HandCalls, HostFuture, OwnedToolContext,
        declares_hand, host_owned_name, nested_tool_input, take_hand, tool_not_available,
    },
};

type Hands = (Arc<str>, Arc<dyn HandCalls>);
type Stored = Arc<Atom<HashMap<String, Arc<RawValue>>>>;

#[derive(Default)]
pub struct LocalCells {
    sessions: Atom<HashMap<Arc<str>, Arc<LocalSession>>>,
    prelude: Option<Arc<str>>,
    host_tools: Vec<Arc<dyn Tool>>,
    hands: Atom<Option<Hands>>,
    journals: Option<CellJournals>,
    default_yield: Option<Duration>,
    stored: Atom<HashMap<Arc<str>, Stored>>,
}

struct LocalSession {
    runtime: CodeModeRuntime,
    turn: Arc<AtomicU64>,
}

impl LocalCells {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn prelude(mut self, source: impl Into<Arc<str>>) -> Self {
        self.prelude = Some(source.into());
        self
    }

    #[must_use]
    pub fn host_tools(mut self, tools: impl IntoIterator<Item = Arc<dyn Tool>>) -> Self {
        self.host_tools.extend(tools);
        self
    }

    #[must_use]
    pub fn journals(mut self, journals: CellJournals) -> Self {
        self.journals = Some(journals);
        self
    }

    #[must_use]
    pub const fn default_yield(mut self, after: Duration) -> Self {
        self.default_yield = Some(after);
        self
    }

    fn toolset(&self, tools: Vec<Arc<dyn Tool>>) -> Arc<dyn CodeModeToolset> {
        Arc::new(LocalTools::new(
            tools,
            &self.host_tools,
            Option::clone(&self.hands.get()),
        ))
    }

    fn existing(&self, session_id: &str) -> Option<Arc<LocalSession>> {
        self.sessions.read(|s| s.get(session_id).cloned())
    }

    fn session(&self, session_id: &str) -> Arc<LocalSession> {
        if let Some(session) = self.existing(session_id) {
            return session;
        }
        let stored = self
            .stored
            .update(|s| Arc::clone(s.entry(Arc::from(session_id)).or_default()));
        self.sessions.update(|sessions| {
            Arc::clone(sessions.entry(Arc::from(session_id)).or_insert_with(|| {
                let turn = Arc::new(AtomicU64::new(0));
                let mut runtime = CodeModeRuntime::new_with_turn(Arc::clone(&turn))
                    .with_stored(Arc::clone(&stored));
                if let Some(prelude) = &self.prelude {
                    runtime = runtime.with_prelude(Arc::clone(prelude));
                }
                if let Some(journals) = &self.journals {
                    runtime = runtime.with_journals(journals.clone());
                }
                if let Some(after) = self.default_yield {
                    runtime.set_default_yield(after);
                }
                Arc::new(LocalSession { runtime, turn })
            }))
        })
    }

    fn release_stored(&self, session_id: &str) {
        self.stored.update(|stored| {
            if stored
                .get(session_id)
                .is_some_and(|v| Arc::strong_count(v) == 1 && v.read(HashMap::is_empty))
            {
                stored.remove(session_id);
            }
        });
    }

    fn cancel_session<'a>(
        &'a self,
        session_id: &'a str,
        turn_only: bool,
        observer: Option<&'a mut dyn CodeModeObserver>,
    ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        let session = if turn_only {
            self.existing(session_id)
        } else {
            self.sessions.update(|s| s.remove(session_id))
        };
        Box::pin(async move {
            if let Some(s) = session {
                if turn_only {
                    s.runtime
                        .control()
                        .terminate_turn(s.turn.load(Ordering::Acquire), observer)
                        .await;
                } else {
                    s.runtime.control().terminate_all(observer).await;
                }
            }
            if !turn_only {
                self.release_stored(session_id);
            }
            Ok(())
        })
    }

    fn recover_inner<'a>(
        &'a self,
        context: ToolContext<'a>,
        tools: Option<Vec<Arc<dyn Tool>>>,
    ) -> HostFuture<'a, Result<Option<CodeModeExecution>, CodeModeHostError>> {
        let session = self.session(context.session_id());
        let toolset = self.toolset(tools.clone().unwrap_or_default());
        let owned = OwnedToolContext::from_context(context);
        Box::pin(async move {
            if let Some(tools) = tools {
                self.adopt(context, tools).await;
            }
            let (session_id, call_id) = (owned.session_id.clone(), owned.call_id.clone());
            let recovered = session
                .runtime
                .recover_with_updates(toolset, owned, &mut NoopObserver)
                .await;
            match recovered {
                None if session.runtime.never_recorded(&session_id, &call_id) => {
                    Err(CodeModeHostError::unrecorded(
                        "the cell recorded no call before its host stopped, so none of its calls ran",
                    ))
                }
                recovered => Ok(recovered),
            }
        })
    }
}

struct LocalTools {
    tools: Vec<(Arc<dyn Tool>, ToolDefinition)>,
    host: Vec<(Arc<dyn Tool>, ToolDefinition)>,
    hands: Option<Hands>,
}

impl LocalTools {
    fn new(tools: Vec<Arc<dyn Tool>>, host_tools: &[Arc<dyn Tool>], hands: Option<Hands>) -> Self {
        let defined = |tool: Arc<dyn Tool>| {
            let def = tool.definition();
            (tool, def)
        };
        Self {
            tools: tools
                .into_iter()
                .map(defined)
                .filter(|(_, d)| !host_owned_name(d.name()))
                .collect(),
            host: host_tools.iter().cloned().map(defined).collect(),
            hands,
        }
    }

    fn route_hand(
        &self,
        found: Option<&(Arc<dyn Tool>, ToolDefinition)>,
        name: &str,
        input: Value,
    ) -> Result<(Value, Option<(&Arc<dyn HandCalls>, String)>), ToolOutput> {
        let Some((here, hands)) = &self.hands else {
            return Ok((input, None));
        };
        let declared = found.is_some_and(|(_, def)| declares_hand(def));
        let (input, hand) = take_hand(declared, hands.auto(name), input)?;
        let remote = hand.filter(|h| h != here.as_ref() && !hands.here(h));
        Ok((input, remote.map(|h| (hands, h))))
    }
}

impl CodeModeToolset for LocalTools {
    fn nested_tool_metadata(&self) -> Vec<Value> {
        let mut seen = HashSet::new();
        self.tools
            .iter()
            .filter(|(_, d)| seen.insert(normalize_identifier(d.name())))
            .filter_map(|(_, d)| {
                let kind = match d {
                    ToolDefinition::Function { .. } | ToolDefinition::ToolSearch { .. } => {
                        "function"
                    }
                    ToolDefinition::Custom { .. } => "freeform",
                    ToolDefinition::Namespace { .. } | ToolDefinition::WebSearch { .. } => {
                        return None;
                    }
                };
                let name = d.name();
                Some(json!({
                    "name": normalize_identifier(name),
                    "tool_name": name,
                    "description": d.description(),
                    "kind": kind,
                    "input_schema": d.parameters().map(|s| s.as_value()),
                    "output_schema": d.output_schema().map(|s| s.as_value()),
                }))
            })
            .collect()
    }

    fn execute_nested<'a>(
        &'a self,
        name: &'a str,
        input: Value,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, ToolOutput> {
        let found = find(&self.tools, name);
        match self.route_hand(found, name, input) {
            Err(_) if found.is_none() => Box::pin(async move { tool_not_available(name) }),
            Err(output) => Box::pin(async move { output }),
            Ok((input, Some((hands, hand)))) => {
                Box::pin(async move { hands.call(&hand, name, input, context).await })
            }
            Ok((input, None)) => execute(found, name, input, context),
        }
    }

    fn execute_host_nested<'a>(
        &'a self,
        name: &'a str,
        input: Value,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, ToolOutput> {
        if name == crate::embedded::COPY_HOST_TOOL {
            let Some((here, hands)) = &self.hands else {
                return Box::pin(async {
                    ToolOutput::error("cross-hand copy is not available in this host")
                });
            };
            let (here, hands) = (Arc::clone(here), Arc::clone(hands));
            return Box::pin(async move {
                let req = match crate::remote::parse_copy_request(input) {
                    Ok(req) => req,
                    Err(err) => return ToolOutput::error(err.to_string()),
                };
                hands
                    .copy(
                        req.from_hand.as_deref().or(Some(here.as_ref())),
                        &req.from_path,
                        req.to_hand.as_deref().or(Some(here.as_ref())),
                        &req.to_path,
                        context,
                    )
                    .await
            });
        }
        execute(
            find(&self.host, name).or_else(|| find(&self.tools, name)),
            name,
            input,
            context,
        )
    }

    fn recover_nested<'a>(
        &'a self,
        name: &'a str,
        input: Value,
        context: ToolContext<'a>,
    ) -> Option<HostFuture<'a, Option<ToolOutput>>> {
        let found = find(&self.tools, name);
        match self.route_hand(found, name, input) {
            Ok((_, Some((hands, hand)))) => {
                Some(Box::pin(async move { hands.recover(&hand, context).await }))
            }
            Ok((input, None)) => {
                let (tool, def) = found?;
                tool.recover(nested_tool_input(def, name, input).ok()?, context)
            }
            Err(_) => None,
        }
    }
}

fn find<'a>(
    tools: &'a [(Arc<dyn Tool>, ToolDefinition)],
    name: &str,
) -> Option<&'a (Arc<dyn Tool>, ToolDefinition)> {
    tools.iter().find(|(_, def)| def.name() == name)
}

fn execute<'a>(
    found: Option<&'a (Arc<dyn Tool>, ToolDefinition)>,
    name: &'a str,
    input: Value,
    context: ToolContext<'a>,
) -> HostFuture<'a, ToolOutput> {
    Box::pin(async move {
        let Some((tool, def)) = found else {
            return tool_not_available(name);
        };
        let input = match nested_tool_input(def, name, input) {
            Ok(input) => input,
            Err(output) => return output,
        };
        tool.execute(input, context)
            .await
            .unwrap_or_else(|e| ToolOutput::error(e.to_string()))
    })
}

impl CodeModeHost for LocalCells {
    fn tool_mode(&self) -> EmbeddedToolMode {
        EmbeddedToolMode::CodeOnly
    }
    fn supports_cells(&self) -> bool {
        true
    }
    fn quiet(&self, session_id: &str) -> bool {
        self.existing(session_id).is_none_or(|s| s.runtime.quiet())
    }
    fn tool_definitions(&self, _: &str) -> Result<Vec<ToolDefinition>, CodeModeHostError> {
        Ok(Vec::new())
    }
    fn describe(&self) -> Option<crate::remote::HandDescription> {
        Some(crate::remote::HandDescription::default())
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
        let session = self.session(context.session_id());
        let tools = self.toolset(tools);
        let context = OwnedToolContext::from_context(context);
        Box::pin(async move {
            let mut ignore = NoopObserver;
            let observer = observer.unwrap_or(&mut ignore);
            Ok(session
                .runtime
                .execute_with_updates(source, tools, context, observer)
                .await)
        })
    }
    fn wait_with_updates<'a>(
        &'a self,
        input: &'a str,
        context: ToolContext<'a>,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        let session = self.session(context.session_id());
        Box::pin(async move {
            Ok(session
                .runtime
                .wait_with_updates(input, context, observer)
                .await)
        })
    }
    fn recover<'a>(
        &'a self,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<Option<CodeModeExecution>, CodeModeHostError>> {
        self.recover_inner(context, None)
    }
    fn recover_with_local_tools<'a>(
        &'a self,
        context: ToolContext<'a>,
        tools: Vec<Arc<dyn Tool>>,
    ) -> HostFuture<'a, Result<Option<CodeModeExecution>, CodeModeHostError>> {
        self.recover_inner(context, Some(tools))
    }
    fn adopt<'a>(
        &'a self,
        context: ToolContext<'a>,
        tools: Vec<Arc<dyn Tool>>,
    ) -> HostFuture<'a, ()> {
        let session = self.session(context.session_id());
        let tools = self.toolset(tools);
        let context = OwnedToolContext::from_context(context);
        Box::pin(async move { session.runtime.adopt(tools, &context).await })
    }
    fn route_hands(&self, name: &str, hands: Arc<dyn HandCalls>) {
        self.hands.set(Some((Arc::from(name), hands)));
    }
    fn begin_turn(&self, session_id: &str) {
        if let Some(session) = self.existing(session_id) {
            session.turn.fetch_add(1, Ordering::AcqRel);
        }
        if let Some(journals) = &self.journals {
            super::spawn(journals.forget_finished(session_id));
        }
    }
    fn preempt_turn<'a>(
        &'a self,
        session_id: &'a str,
    ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        if let Some(session) = self.existing(session_id) {
            session.runtime.control().preempt_turn();
        }
        Box::pin(async { Ok(()) })
    }
    fn settle_preempt(&self, session_id: &str) {
        if let Some(session) = self.existing(session_id) {
            session.runtime.control().settle_preempt();
        }
    }
    fn detach_turn(
        &self,
        session_id: &str,
        observer: &mut (dyn FnMut(&str) -> Box<dyn CodeModeObserver> + Send),
    ) {
        if let Some(session) = self.existing(session_id) {
            let turn = session.turn.load(Ordering::Acquire);
            let _ = session
                .runtime
                .control()
                .detach_turn(turn, observer)
                .now_or_never();
        }
    }
    fn cancel_turn<'a>(&'a self, sid: &'a str) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        self.cancel_session(sid, true, None)
    }
    fn cancel_turn_with_updates<'a>(
        &'a self,
        sid: &'a str,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        self.cancel_session(sid, true, Some(observer))
    }
    fn cancel<'a>(&'a self, sid: &'a str) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        self.cancel_session(sid, false, None)
    }
    fn cancel_with_updates<'a>(
        &'a self,
        sid: &'a str,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        self.cancel_session(sid, false, Some(observer))
    }
}
