use std::{
    collections::BTreeMap,
    fmt,
    sync::{Arc, Weak},
};

use nanocode_sync::Atom;
use serde_json::{Value, json};

use super::{HandDescription, HandPermission};
use crate::{
    Tool, ToolContext, ToolDefinition, ToolInput, ToolOutput, ToolResult,
    embedded::{
        CodeModeExecution, CodeModeHost, CodeModeHostError, CodeModeObserver, CodeModeUpdate,
        EmbeddedToolMode, HandCalls, HostFuture, JobNotices, NestedToolCall,
    },
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExecutorSelection {
    Local,
    Executor(Arc<str>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecutorReason {
    ExplicitSession,
    PromptHand,
    OnlyHand,
    Inherited,
    Default,
    Fallback,
    Local,
}

impl fmt::Display for ExecutorReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::ExplicitSession => "explicit session",
            Self::PromptHand => "prompt hand",
            Self::OnlyHand => "only eligible script hand",
            Self::Inherited => "inherited",
            Self::Default => "default",
            Self::Fallback => "fallback",
            Self::Local => "local",
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecutorReadiness {
    Ready,
    WaitingForReplacement,
    Disconnected,
    ToolsOnly,
}

impl fmt::Display for ExecutorReadiness {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Ready => "ready",
            Self::WaitingForReplacement => "waiting for a replacement hand",
            Self::Disconnected => "disconnected",
            Self::ToolsOnly => "tools only",
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecutorSnapshot {
    target: Option<ExecutorSelection>,
    reason: ExecutorReason,
    readiness: ExecutorReadiness,
}

impl ExecutorSnapshot {
    #[must_use]
    pub const fn target(&self) -> Option<&ExecutorSelection> {
        self.target.as_ref()
    }
    #[must_use]
    pub const fn reason(&self) -> ExecutorReason {
        self.reason
    }
    #[must_use]
    pub const fn readiness(&self) -> ExecutorReadiness {
        self.readiness
    }
}

#[derive(Clone)]
pub struct HandRoute {
    pub name: Arc<str>,
    pub host: Option<Arc<dyn CodeModeHost>>,
}

#[derive(Clone)]
pub enum Placement {
    Local,
    Hand(HandRoute),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HandRequestDecision {
    Allow,
    Pending(String),
    Deny(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HandCallDecision {
    Allow,
    Refuse(String),
}

pub trait HandAuthorizer: Send + Sync + 'static {
    fn authorize_request<'a>(
        &'a self,
        _session_id: &'a str,
        _hand: &'a str,
        _capability: &'a str,
        _reason: &'a str,
    ) -> HostFuture<'a, HandRequestDecision> {
        Box::pin(async { HandRequestDecision::Allow })
    }

    fn authorize_call<'a>(
        &'a self,
        _session_id: &'a str,
        _hand: &'a str,
        _name: &'a str,
        _input: &'a Value,
    ) -> HostFuture<'a, HandCallDecision> {
        Box::pin(async { HandCallDecision::Allow })
    }
}

#[derive(Clone, Default)]
pub struct CodeModeExecutors {
    state: Arc<Atom<State>>,
    changed: Arc<nanocode_sync::Notify>,
    session: Option<Arc<Entered>>,
}

struct Entered {
    session_id: Box<str>,
    root: Option<Box<str>>,
    backend: Option<Box<str>>,
}

impl Entered {
    fn entered(&self, state: &State) -> bool {
        state.idle()
            || state.sessions.get(&*self.session_id).is_some_and(|s| {
                s.root == self.root && (self.backend.is_none() || s.backend == self.backend)
            })
    }

    fn enter(&self, state: &mut State) {
        let session = state.sessions.entry(self.session_id.clone()).or_default();
        session.root.clone_from(&self.root);
        if self.backend.is_some() {
            session.backend.clone_from(&self.backend);
        }
    }
}

#[derive(Clone, Default)]
struct State {
    executors: BTreeMap<Arc<str>, Arc<dyn CodeModeHost>>,
    selections: nanocode_sync::Map<Box<str>, SessionSelection>,
    default: Option<Arc<str>>,
    fallback: Option<Arc<str>>,
    awaiting: bool,
    sessions: nanocode_sync::Map<Box<str>, Session>,
    authorizer: Option<Arc<dyn HandAuthorizer>>,
}

#[derive(Clone)]
enum SessionSelection {
    Explicit(ExecutorSelection),
    PromptHand(Arc<str>),
    OnlyHand(Arc<str>),
}

impl SessionSelection {
    const fn reason(&self) -> ExecutorReason {
        match self {
            Self::Explicit(_) => ExecutorReason::ExplicitSession,
            Self::PromptHand(_) => ExecutorReason::PromptHand,
            Self::OnlyHand(_) => ExecutorReason::OnlyHand,
        }
    }

    const fn executor(&self) -> Option<&Arc<str>> {
        match self {
            Self::Explicit(ExecutorSelection::Local) => None,
            Self::Explicit(ExecutorSelection::Executor(n))
            | Self::PromptHand(n)
            | Self::OnlyHand(n) => Some(n),
        }
    }
}

#[derive(Clone, Default)]
struct Session {
    root: Option<Box<str>>,
    backend: Option<Box<str>>,
    touched: Vec<Arc<str>>,
    cells: Vec<(Box<str>, Option<Arc<str>>)>,
}

impl State {
    fn idle(&self) -> bool {
        self.executors.is_empty()
            && self.selections.is_empty()
            && self.default.is_none()
            && self.fallback.is_none()
            && !self.awaiting
    }

    fn root(&self, session_id: &str) -> Option<&str> {
        self.sessions.get(session_id)?.root.as_deref()
    }

    fn backend(&self, session_id: &str) -> Option<Box<str>> {
        self.sessions.get(session_id)?.backend.clone()
    }

    fn session_selection(
        &self,
        session_id: Option<&str>,
        root: Option<&str>,
    ) -> Option<(&SessionSelection, ExecutorReason)> {
        if let Some(sel) = session_id.and_then(|id| self.selections.get(id)) {
            return Some((sel, sel.reason()));
        }
        Some((self.selections.get(root?)?, ExecutorReason::Inherited))
    }

    fn resolve_selection(
        &self,
        selection: Option<(&SessionSelection, ExecutorReason)>,
    ) -> (ExecutorSelection, ExecutorReason) {
        if let Some((sel, reason)) = selection {
            let resolved = sel.executor().map_or(ExecutorSelection::Local, |n| {
                ExecutorSelection::Executor(Arc::clone(n))
            });
            return (resolved, reason);
        }
        if let Some(name) = self
            .default
            .as_ref()
            .filter(|n| self.executors.get(*n).is_none_or(|h| h.runs_cells()))
        {
            return (
                ExecutorSelection::Executor(Arc::clone(name)),
                ExecutorReason::Default,
            );
        }
        if let Some(name) = &self.fallback {
            return (
                ExecutorSelection::Executor(Arc::clone(name)),
                ExecutorReason::Fallback,
            );
        }
        (ExecutorSelection::Local, ExecutorReason::Local)
    }

    fn resolve(&self, session_id: &str) -> ExecutorSelection {
        self.resolve_selection(self.session_selection(Some(session_id), self.root(session_id)))
            .0
    }

    fn awaits_replacement(&self, has_session_selection: bool) -> bool {
        self.awaiting
            && !has_session_selection
            && self
                .default
                .as_ref()
                .is_none_or(|name| !self.executors.contains_key(name))
    }

    fn placement(&self, session_id: &str) -> Placement {
        match self.resolve(session_id) {
            ExecutorSelection::Local => Placement::Local,
            ExecutorSelection::Executor(name) => Placement::Hand(HandRoute {
                host: self.executors.get(&name).cloned(),
                name,
            }),
        }
    }

    fn attached(&self) -> String {
        if self.executors.is_empty() {
            return "no hands are attached".into();
        }
        let names = self
            .executors
            .keys()
            .map(|n| &**n)
            .collect::<Vec<_>>()
            .join(", ");
        format!("attached hands: {names}")
    }

    fn forget_executor(&mut self, name: &str) {
        for (_, places) in self.sessions.iter_mut() {
            places.touched.retain(|t| &**t != name);
            places.cells.retain(|(_, p)| p.as_deref() != Some(name));
        }
    }
}

struct Delivered<'o> {
    observer: Option<&'o mut dyn CodeModeObserver>,
    printed: String,
    returned: Vec<String>,
    running: Vec<(String, String)>,
}

impl<'o> Delivered<'o> {
    fn new(observer: Option<&'o mut dyn CodeModeObserver>) -> Self {
        Self {
            observer,
            printed: String::new(),
            returned: Vec::new(),
            running: Vec::new(),
        }
    }

    fn returned(call: &NestedToolCall) -> String {
        let outcome = match call
            .structured_result
            .get("exit_code")
            .and_then(Value::as_i64)
        {
            Some(code) => format!("exit code {code}"),
            None if call.success => "returned".to_owned(),
            None => "failed".to_owned(),
        };
        let output = match &call.output {
            crate::ToolOutputBody::Text(text) => text.clone(),
            crate::ToolOutputBody::Content(content) => content
                .iter()
                .filter_map(|item| match item {
                    crate::ToolOutputContent::InputText { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        };
        format!(
            "\n- {} {outcome} after {:.1} s:\n{}",
            call.name,
            std::time::Duration::from_nanos(call.duration_ns).as_secs_f64(),
            output.trim_end()
        )
    }

    fn summary(&self) -> String {
        let mut text = String::new();
        if !self.printed.is_empty() {
            text.push_str("\nThe script printed before this:\n");
            text.push_str(self.printed.trim_end());
        }
        if !self.returned.is_empty() {
            text.push_str(&format!(
                "\n{} nested call(s) returned before this:",
                self.returned.len()
            ));
            for returned in &self.returned {
                text.push_str(returned);
            }
        }
        if !self.running.is_empty() {
            let names = self
                .running
                .iter()
                .map(|(_, n)| n.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            text.push_str(&format!(
                "\nStill running, with an unknown outcome: {names}. Check what each did before calling it again."
            ));
        }
        text
    }
}

impl CodeModeObserver for Delivered<'_> {
    fn update(&mut self, update: CodeModeUpdate<'_>) {
        match &update {
            CodeModeUpdate::NestedCallStarted { call_id, name, .. } => {
                self.running
                    .push(((*call_id).to_owned(), (*name).to_owned()));
            }
            CodeModeUpdate::NestedCallCompleted(call) => {
                self.running.retain(|(id, _)| *id != call.call_id);
                self.returned.push(Self::returned(call));
            }
            CodeModeUpdate::Notification(n) => {
                if !self.printed.is_empty() {
                    self.printed.push('\n');
                }
                self.printed.push_str(&n.text);
            }
        }
        if let Some(observer) = self.observer.as_deref_mut() {
            observer.update(update);
        }
    }

    fn completed(&mut self) {
        if let Some(observer) = self.observer.as_deref_mut() {
            observer.completed();
        }
    }

    fn cell_terminated(&mut self, origin_call_id: &str, output: &str) {
        if let Some(observer) = self.observer.as_deref_mut() {
            observer.cell_terminated(origin_call_id, output);
        }
    }
}

fn disconnected(name: &str) -> CodeModeHostError {
    CodeModeHostError::new(format!(
        "hand `{name}` selected for this session is not connected; nothing was dispatched"
    ))
}

pub const PLACEMENT_INSTRUCTIONS: &str = "Code Mode scripts run on one machine: the hand that sent the prompt, the only attached hand, or the session's configured executor. Inside a script any tool call runs on another attached hand when its arguments include hand: \"<name>\", so one script can work on several machines at once, for example with Promise.all; tools.hands() lists them. Use `await copy(\"handA:/src\", \"handB:/dst\")` (or `await copy(\"./local\", \"handB:/dst\")`) to stream files or directories directly between hands at network speed with SHA-256 verification. Relative paths resolve from each hand's working directory; query pwd through the shell when an absolute path is needed.";

const HANDS_DESCRIPTION: &str = "List the hands attached to this session: whole machines, each with its own files, processes and tools. `hands` names them, `here` names the hand this script runs on, or is null on the brain's own machine, and `about` describes each: its platform, shell and OS version, working directory, tools, and capabilities such as a phone's photos or a browser's location, each with a `permission` of granted, prompt or denied. For a hand with reported permissions, `permission_source` is `live` after a successful refresh or `last_advertised` when a failed refresh leaves the catalog permissions in use. Inside exec, any tool call runs on another hand when its arguments include `hand: \"<name>\"`, for example `await Promise.all(names.map(hand => tools.exec_command({ cmd: \"uptime\", hand })))`; a freeform tool takes `{ input, hand }`. Calls without `hand` run where the script runs. Naming a hand that is not attached fails without running anything, and a hand lost mid-call leaves that call's outcome unknown. A capability whose permission is prompt needs the hand's user to allow it: `tools.hands({ request: { hand, capability, reason } })` asks them, with `reason` shown to them, and answers the new permission; a capability's tools may also ask on their first call. A hand whose `about` says `tools_only`, such as a browser tab or a phone, runs no scripts: call its tools with `hand` from a script that runs elsewhere. A machine that only runs scripts and has no tools or capabilities of its own is not a hand to call: it is listed only when it is `here`.";

struct ExecutorCalls {
    state: Weak<Atom<State>>,
    session: Option<Arc<Entered>>,
}

impl HandCalls for ExecutorCalls {
    fn here(&self, _hand: &str) -> bool {
        false
    }

    fn call<'a>(
        &'a self,
        hand: &'a str,
        name: &'a str,
        input: Value,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, ToolOutput> {
        Box::pin(async move {
            match self.state.upgrade() {
                Some(state) => {
                    CodeModeExecutors {
                        state,
                        changed: Arc::default(),
                        session: self.session.clone(),
                    }
                    .call_on(hand, name, input, context)
                    .await
                }
                None => ToolOutput::error("this session's hands are gone; nothing was dispatched"),
            }
        })
    }

    fn recover<'a>(
        &'a self,
        hand: &'a str,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, Option<ToolOutput>> {
        Box::pin(async move {
            let host = self
                .state
                .upgrade()?
                .read(|s| s.executors.get(hand).cloned())?;
            match host.recover_call(context).await {
                Ok(output) => output,
                Err(error) if error.is_unsent() => {
                    Some(ToolOutput::error(format!("hand `{hand}`: {error}")))
                }
                Err(_) => None,
            }
        })
    }

    fn call_once<'a>(
        &'a self,
        hand: &'a str,
        name: &'a str,
        input: Value,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, ToolOutput> {
        Box::pin(async move {
            if let Some(host) = self
                .state
                .upgrade()
                .and_then(|s| s.read(|s| s.executors.get(hand).cloned()))
            {
                match host.recover_call(context).await {
                    Ok(Some(output)) => return output,
                    Ok(None) => {
                        return ToolOutput::error(format!(
                            "hand `{hand}`: an earlier brain dispatched this call and its outcome is unknown; it was not retried"
                        ));
                    }
                    Err(error) if error.is_unsent() => {}
                    Err(error) => return ToolOutput::error(format!("hand `{hand}`: {error}")),
                }
            }
            self.call(hand, name, input, context).await
        })
    }

    fn copy<'a>(
        &'a self,
        from_hand: Option<&'a str>,
        from_path: &'a str,
        to_hand: Option<&'a str>,
        to_path: &'a str,
        _context: ToolContext<'a>,
    ) -> HostFuture<'a, ToolOutput> {
        Box::pin(async move {
            let Some(state) = self.state.upgrade() else {
                return ToolOutput::error("this session's hands are gone; nothing was copied");
            };
            let resolved = state.read(|state| {
                let default = state.default.as_deref().or_else(|| {
                    (state.executors.len() == 1)
                        .then(|| state.executors.keys().next().map(AsRef::<str>::as_ref))
                        .flatten()
                });
                let (Some(from_name), Some(to_name)) = (from_hand.or(default), to_hand.or(default))
                else {
                    return Err(
                        "copy requires explicit hand names when multiple hands are attached"
                            .to_owned(),
                    );
                };
                let from_host = state
                    .executors
                    .get(from_name)
                    .cloned()
                    .ok_or_else(|| format!("hand `{from_name}` is not attached"))?;
                let to_host = state
                    .executors
                    .get(to_name)
                    .cloned()
                    .ok_or_else(|| format!("hand `{to_name}` is not attached"))?;
                Ok((from_host, to_host, from_name == to_name))
            });
            let (from_host, to_host, same_hand) = match resolved {
                Ok(pair) => pair,
                Err(msg) => {
                    return ToolOutput::error(msg.clone()).with_structured_result(json!(msg));
                }
            };
            match super::copy_between(
                from_host.as_ref(),
                from_path,
                to_host.as_ref(),
                to_path,
                same_hand,
            )
            .await
            {
                Ok(result) => result.into_tool_output(),
                Err(error) => {
                    let msg = format!("cross-hand copy failed: {error}");
                    ToolOutput::error(msg.clone()).with_structured_result(json!(msg))
                }
            }
        })
    }
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum PermissionSource {
    Live,
    LastAdvertised,
}

#[derive(serde::Serialize)]
struct HandInventory {
    #[serde(flatten)]
    description: HandDescription,
    #[serde(skip_serializing_if = "Option::is_none")]
    permission_source: Option<PermissionSource>,
}

impl HandInventory {
    async fn describe(host: &dyn CodeModeHost) -> Option<Self> {
        let mut description = host.describe()?;
        let permission_source = if description.capabilities.is_empty() {
            None
        } else {
            let source = match host.capabilities().await {
                Ok(capabilities) => {
                    description.capabilities = capabilities;
                    PermissionSource::Live
                }
                Err(_) => PermissionSource::LastAdvertised,
            };
            (!description.capabilities.is_empty()).then_some(source)
        };
        Some(Self {
            description,
            permission_source,
        })
    }
}

async fn hand_inventory(
    executors: &BTreeMap<Arc<str>, Arc<dyn CodeModeHost>>,
    here: Value,
) -> Value {
    let described: Vec<_> =
        nanocode_sync::future::join_all(executors.iter().map(|(name, host)| async move {
            (name.to_string(), HandInventory::describe(&**host).await)
        }))
        .await
        .into_iter()
        .filter(|(name, inv)| {
            here.as_str() == Some(name.as_str())
                || inv.as_ref().is_none_or(|i| {
                    !i.description.tools.is_empty() || !i.description.capabilities.is_empty()
                })
        })
        .collect();
    let names: Vec<_> = described
        .iter()
        .map(|(n, _)| Value::String(n.clone()))
        .collect();
    let about: serde_json::Map<_, _> = described
        .into_iter()
        .filter_map(|(n, inv)| Some((n, serde_json::to_value(inv?).ok()?)))
        .collect();
    if about.is_empty() {
        json!({"hands": names, "here": here})
    } else {
        json!({"hands": names, "here": here, "about": about})
    }
}

pub struct HandsTool(CodeModeExecutors);

impl Tool for HandsTool {
    fn definition(&self) -> ToolDefinition {
        static DEFINITION: std::sync::LazyLock<ToolDefinition> = std::sync::LazyLock::new(|| {
            ToolDefinition::function(
                "hands",
                HANDS_DESCRIPTION,
                nanocode_tools::json_schema!({
                    "type": "object",
                    "properties": {
                        "request": {
                            "type": "object",
                            "description": "Ask a hand's user to allow one of its capabilities",
                            "properties": {
                                "hand": {"type": "string"},
                                "capability": {"type": "string"},
                                "reason": {"type": "string", "description": "Why the task needs it, shown to the user"}
                            },
                            "required": ["hand", "capability", "reason"],
                            "additionalProperties": false
                        }
                    },
                    "additionalProperties": false
                }),
            )
        });
        DEFINITION.clone()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn execute<'life0, 'life1, 'async_trait>(
        &'life0 self,
        input: ToolInput,
        context: ToolContext<'life1>,
    ) -> HostFuture<'async_trait, ToolResult>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        let here = match self.0.selection(context.session_id()) {
            ExecutorSelection::Executor(name) => Value::String(name.to_string()),
            ExecutorSelection::Local => Value::Null,
        };
        let (executors, authorizer) = self
            .0
            .state
            .read(|s| (s.executors.clone(), s.authorizer.clone()));
        let session_id = context.session_id().to_owned();
        let input = match &input {
            ToolInput::Function(raw) => serde_json::from_str::<Value>(raw.get()).ok(),
            ToolInput::SharedFunction(raw) => serde_json::from_str::<Value>(raw.get()).ok(),
            ToolInput::Freeform(text) => serde_json::from_str::<Value>(text).ok(),
        }
        .unwrap_or(Value::Null);
        Box::pin(async move {
            if let Some(request) = input.get("request") {
                let field = |k: &str| request.get(k).and_then(Value::as_str).unwrap_or_default();
                let (hand, capability, reason) =
                    (field("hand"), field("capability"), field("reason"));
                let host = executors.get(hand).ok_or_else(|| {
                    format!("hand `{hand}` is not attached; nothing was requested")
                })?;
                if let Some(auth) = &authorizer {
                    match auth
                        .authorize_request(&session_id, hand, capability, reason)
                        .await
                    {
                        HandRequestDecision::Allow => {}
                        HandRequestDecision::Pending(pending) => {
                            let res = json!({"hand": hand, "capability": capability, "permission": HandPermission::Prompt, "reason": pending});
                            return Ok(ToolOutput::json(&res).with_structured_result(res));
                        }
                        HandRequestDecision::Deny(denied) => return Err(denied.into()),
                    }
                }
                let permission = host
                    .request_capability(capability, reason)
                    .await
                    .map_err(|e| e.to_string())?;
                let res = json!({"hand": hand, "capability": capability, "permission": permission});
                return Ok(ToolOutput::json(&res).with_structured_result(res));
            }
            let result = hand_inventory(&executors, here).await;
            Ok(ToolOutput::json(&result).with_structured_result(result))
        })
    }
}

impl CodeModeExecutors {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(
        &self,
        name: impl Into<Arc<str>>,
        host: Arc<dyn CodeModeHost>,
    ) -> Option<Arc<dyn CodeModeHost>> {
        let name = name.into();
        host.route_hands(&name, self.calls());
        let previous = self.state.update(|state| {
            let previous = state.executors.insert(Arc::clone(&name), Arc::clone(&host));
            if previous.is_some() {
                state.forget_executor(&name);
            }
            previous
        });
        self.changed.notify_waiters();
        previous
    }

    pub fn set_authorizer(&self, authorizer: Option<Arc<dyn HandAuthorizer>>) {
        self.state.update(|s| s.authorizer.clone_from(&authorizer));
    }

    fn notify_update<R>(&self, f: impl FnMut(&mut State) -> R) -> R {
        let out = self.state.update(f);
        self.changed.notify_waiters();
        out
    }

    pub fn await_replacement(&self, awaiting: bool) {
        self.notify_update(|s| s.awaiting = awaiting);
    }

    #[must_use]
    pub fn awaiting_replacement(&self) -> bool {
        self.state.read(|s| s.awaits_replacement(false))
    }

    async fn wait_until<T>(&self, mut check: impl FnMut() -> Option<T>) -> T {
        loop {
            let notified = self.changed.notified();
            let mut notified = std::pin::pin!(notified);
            notified.as_mut().enable();
            if let Some(value) = check() {
                return value;
            }
            notified.await;
        }
    }

    pub async fn replacement(&self) -> Option<(Arc<str>, Arc<dyn CodeModeHost>)> {
        self.wait_until(|| {
            let (awaiting, connected) = self.state.read(|s| {
                (
                    s.awaiting,
                    s.default
                        .as_ref()
                        .and_then(|n| s.executors.get(n).map(|h| (Arc::clone(n), Arc::clone(h)))),
                )
            });
            (connected.is_some() || !awaiting).then_some(connected)
        })
        .await
    }

    pub async fn ready_placement(&self, session_id: &str) -> Placement {
        self.wait_until(|| {
            (!self.read(session_id, |s| {
                s.awaits_replacement(
                    s.session_selection(Some(session_id), s.root(session_id))
                        .is_some(),
                )
            }))
            .then(|| self.placement(session_id))
        })
        .await
    }

    pub fn remove(&self, name: &str) -> Option<Arc<dyn CodeModeHost>> {
        self.state.update(|s| {
            let removed = s.executors.remove(name);
            if removed.is_some() {
                s.forget_executor(name);
            }
            removed
        })
    }

    pub fn remove_host(&self, name: &str, host: &Arc<dyn CodeModeHost>) -> bool {
        self.state
            .try_update(|s| {
                s.executors
                    .get(name)
                    .is_some_and(|cur| Arc::ptr_eq(cur, host))
                    .then(|| {
                        s.executors.remove(name);
                        s.forget_executor(name);
                    })
            })
            .is_some()
    }

    #[must_use]
    pub fn get(&self, name: &str) -> Option<Arc<dyn CodeModeHost>> {
        self.state.read(|s| s.executors.get(name).cloned())
    }

    pub fn connected(&self, name: &str) -> Result<Arc<dyn CodeModeHost>, CodeModeHostError> {
        self.get(name).ok_or_else(|| disconnected(name))
    }

    #[must_use]
    pub fn names(&self) -> Vec<Arc<str>> {
        self.state.read(|s| s.executors.keys().cloned().collect())
    }

    #[must_use]
    pub fn calls(&self) -> Arc<dyn HandCalls> {
        Arc::new(ExecutorCalls {
            state: Arc::downgrade(&self.state),
            session: self.session.clone(),
        })
    }

    #[must_use]
    pub fn for_session(
        &self,
        session_id: &str,
        root_session_id: &str,
        backend: Option<&str>,
    ) -> Self {
        Self {
            state: Arc::clone(&self.state),
            changed: Arc::clone(&self.changed),
            session: Some(Arc::new(Entered {
                session_id: session_id.into(),
                root: (session_id != root_session_id).then(|| root_session_id.into()),
                backend: backend.map(Into::into),
            })),
        }
    }

    fn entered_session(&self, session_id: &str) -> Option<&Entered> {
        self.session
            .as_deref()
            .filter(|s| *s.session_id == *session_id)
    }

    fn read<R>(&self, session_id: &str, read: impl Fn(&State) -> R) -> R {
        let Some(session) = self.entered_session(session_id) else {
            return self.state.read(read);
        };
        loop {
            if let Some(output) = self.state.read(|s| session.entered(s).then(|| read(s))) {
                return output;
            }
            self.state.update(|s| session.enter(s));
        }
    }

    #[must_use]
    pub fn tool(&self) -> HandsTool {
        HandsTool(self.clone())
    }

    pub async fn call_on(
        &self,
        hand: &str,
        name: &str,
        input: Value,
        context: ToolContext<'_>,
    ) -> ToolOutput {
        let session_id = context.session_id();
        let authorizer = self.state.read(|s| {
            s.authorizer
                .clone()
                .filter(|_| s.executors.contains_key(hand))
        });
        if let Some(auth) = authorizer
            && let HandCallDecision::Refuse(refusal) =
                auth.authorize_call(session_id, hand, name, &input).await
        {
            return ToolOutput::error(refusal);
        }
        let host = self.state.modify(|state| {
            let Some((hand, host)) = state
                .executors
                .get_key_value(hand)
                .map(|(h, host)| (Arc::clone(h), Arc::clone(host)))
            else {
                return Err(state.attached());
            };
            let places = state.sessions.entry(session_id.into()).or_default();
            if !places.touched.contains(&hand) {
                places.touched.push(hand);
            }
            Ok(host)
        });
        let host = match host {
            Ok(host) => host,
            Err(attached) => {
                return ToolOutput::error(format!(
                    "hand `{hand}` is not attached ({attached}); nothing was dispatched"
                ));
            }
        };
        if let Some(backend) = self.read(session_id, |s| s.backend(session_id)) {
            host.bind_session(session_id, &backend);
        }
        host.call(name, input, context)
            .await
            .unwrap_or_else(|e| ToolOutput::error(format!("hand `{hand}`: {e}")))
    }

    pub fn select(&self, session_id: &str, selection: Option<ExecutorSelection>) {
        self.notify_update(|s| match &selection {
            Some(sel) => {
                s.selections
                    .insert(session_id.into(), SessionSelection::Explicit(sel.clone()));
            }
            None => {
                s.selections.remove(session_id);
            }
        });
    }

    pub fn select_prompt_hand(&self, session_id: &str, sender: Option<&str>) {
        self.state.update(|state| {
            let runs = |name: &str| state.executors.get(name).is_none_or(|h| h.runs_cells());
            let selection = sender
                .filter(|s| runs(s))
                .map(|n| SessionSelection::PromptHand(Arc::from(n)))
                .or_else(|| {
                    let mut cells = state
                        .executors
                        .keys()
                        .filter(|n| runs(n) && state.fallback.as_deref() != Some(&***n));
                    match (state.default.is_none(), cells.next(), cells.next()) {
                        (true, Some(only), None) => {
                            Some(SessionSelection::OnlyHand(Arc::clone(only)))
                        }
                        _ => None,
                    }
                });
            match selection {
                Some(sel) => {
                    state.selections.insert(session_id.into(), sel);
                }
                None => {
                    state.selections.remove(session_id);
                }
            }
        });
        self.changed.notify_waiters();
    }

    #[must_use]
    pub fn selection(&self, session_id: &str) -> ExecutorSelection {
        self.read(session_id, |s| s.resolve(session_id))
    }

    #[must_use]
    pub fn selection_snapshot(&self, session_id: Option<&str>) -> ExecutorSnapshot {
        self.state.read(|state| {
            let root = session_id.and_then(|id| match self.entered_session(id) {
                Some(s) => s.root.as_deref(),
                None => state.root(id),
            });
            let override_sel = state.session_selection(session_id, root);
            let (selection, reason) = state.resolve_selection(override_sel);
            let readiness = if state.awaits_replacement(override_sel.is_some()) {
                ExecutorReadiness::WaitingForReplacement
            } else {
                match &selection {
                    ExecutorSelection::Local => ExecutorReadiness::Ready,
                    ExecutorSelection::Executor(name) => match state.executors.get(name) {
                        Some(h) if h.runs_cells() => ExecutorReadiness::Ready,
                        Some(_) => ExecutorReadiness::ToolsOnly,
                        None => ExecutorReadiness::Disconnected,
                    },
                }
            };
            let target = match (readiness, reason) {
                (
                    ExecutorReadiness::WaitingForReplacement,
                    ExecutorReason::Local | ExecutorReason::Fallback,
                ) => None,
                _ => Some(selection),
            };
            ExecutorSnapshot {
                target,
                reason,
                readiness,
            }
        })
    }

    #[must_use]
    pub fn placement(&self, session_id: &str) -> Placement {
        let (placement, backend) = self.read(session_id, |s| {
            (s.placement(session_id), s.backend(session_id))
        });
        if let Placement::Hand(HandRoute {
            host: Some(host), ..
        }) = &placement
            && let Some(backend) = backend
        {
            host.bind_session(session_id, &backend);
        }
        placement
    }

    pub fn set_default(&self, name: Option<Arc<str>>) {
        self.notify_update(|s| s.default.clone_from(&name));
    }

    pub fn set_fallback(&self, name: Option<Arc<str>>) {
        self.notify_update(|s| s.fallback.clone_from(&name));
    }

    #[must_use]
    pub fn default_executor(&self) -> Option<Arc<str>> {
        self.state.read(|s| s.default.clone())
    }

    pub fn clear_selections(&self, name: &str) {
        self.state.update(|s| {
            s.selections
                .retain(|_, sel| sel.executor().map(AsRef::as_ref) != Some(name));
            if s.default.as_deref() == Some(name) {
                s.default = None;
            }
            if s.fallback.as_deref() == Some(name) {
                s.fallback = None;
            }
        });
    }

    pub fn link(&self, session_id: &str, root_session_id: &str) {
        if session_id != root_session_id {
            self.state.update(|s| {
                s.sessions.entry(session_id.into()).or_default().root =
                    Some(root_session_id.into());
            });
        }
    }

    pub fn forget(&self, session_id: &str) {
        if self
            .state
            .read(|s| s.sessions.contains_key(session_id) || s.selections.contains_key(session_id))
        {
            self.state.update(|s| {
                s.selections.remove(session_id);
                s.sessions.remove(session_id);
            });
        }
    }

    pub fn record(
        &self,
        session_id: &str,
        executor: Option<&Arc<str>>,
        execution: &CodeModeExecution,
    ) {
        let recorded = self.state.read(|state| {
            let session = state.sessions.get(session_id);
            executor.is_none_or(|n| session.is_some_and(|s| s.touched.contains(n)))
                && execution.cell.as_ref().is_none_or(|cell| {
                    !cell.running
                        && !session.is_some_and(|s| {
                            s.cells
                                .iter()
                                .any(|(o, p)| **o == *cell.origin_call_id && p.as_ref() == executor)
                        })
                })
        });
        if recorded {
            return;
        }
        self.state.update(|state| {
            let places = state.sessions.entry(session_id.into()).or_default();
            if let Some(name) = executor
                && !places.touched.contains(name)
            {
                places.touched.push(Arc::clone(name));
            }
            if let Some(cell) = &execution.cell {
                places
                    .cells
                    .retain(|(o, p)| **o != *cell.origin_call_id || p.as_ref() != executor);
                if cell.running {
                    places
                        .cells
                        .push((cell.origin_call_id.as_str().into(), executor.cloned()));
                }
            }
        });
    }

    #[must_use]
    pub fn wait_route(&self, session_id: &str) -> Vec<Option<Arc<str>>> {
        self.read(session_id, |state| {
            let mut places = Vec::new();
            let mut push = |place: Option<Arc<str>>| {
                if !places.contains(&place) {
                    places.push(place);
                }
            };
            if let Some(session) = state.sessions.get(session_id) {
                for (_, place) in session.cells.iter().rev() {
                    push(place.clone());
                }
            }
            push(match state.resolve(session_id) {
                ExecutorSelection::Local => None,
                ExecutorSelection::Executor(name) => Some(name),
            });
            if state.fallback.is_some() {
                push(state.fallback.clone());
            }
            places
        })
    }

    #[must_use]
    pub const fn missing_cell(execution: &CodeModeExecution) -> bool {
        !execution.success && execution.cell.is_none()
    }

    #[must_use]
    pub fn failed(error: &CodeModeHostError) -> CodeModeExecution {
        CodeModeExecution {
            cell: None,
            output: crate::ToolOutputBody::Text(format!("Script failed\nOutput:\n{error}")),
            success: false,
            nested_calls: Vec::new(),
            notifications: Vec::new(),
            truncated: false,
        }
    }

    fn failed_after(error: &CodeModeHostError, delivered: &Delivered<'_>) -> CodeModeExecution {
        let mut execution = Self::failed(error);
        if let crate::ToolOutputBody::Text(text) = &mut execution.output
            && !crate::sim::mutated(crate::sim::Mutation::FailureDropsDelivered)
        {
            text.push_str(&delivered.summary());
        }
        execution
    }

    fn unselected(&self) -> CodeModeHostError {
        CodeModeHostError::new(format!(
            "no hand is selected to run this session's scripts ({}); nothing was dispatched",
            self.state.read(State::attached)
        ))
    }

    #[must_use]
    pub fn touched(&self, session_id: &str) -> Vec<Arc<dyn CodeModeHost>> {
        self.state.read(|state| {
            state
                .sessions
                .get(session_id)
                .map(|s| {
                    s.touched
                        .iter()
                        .filter_map(|n| state.executors.get(n).cloned())
                        .collect()
                })
                .unwrap_or_default()
        })
    }

    fn stoppable(&self, session_id: &str) -> Vec<Arc<dyn CodeModeHost>> {
        let mut hosts = self.touched(session_id);
        if let Placement::Hand(HandRoute {
            host: Some(host), ..
        }) = self.placement(session_id)
            && !hosts.iter().any(|t| Arc::ptr_eq(t, &host))
        {
            hosts.push(host);
        }
        hosts
    }

    fn placed_host(&self, session_id: &str) -> Option<Arc<dyn CodeModeHost>> {
        match self.read(session_id, |s| s.placement(session_id)) {
            Placement::Hand(HandRoute { host, .. }) => host,
            Placement::Local => None,
        }
    }

    pub fn settle_cells(&self, session_id: &str) {
        if self.state.read(|s| {
            s.sessions
                .get(session_id)
                .is_some_and(|s| !s.cells.is_empty())
        }) {
            self.state.update(|s| {
                if let Some(session) = s.sessions.get_mut(session_id) {
                    session.cells.clear();
                }
            });
        }
    }

    pub async fn execute_on(
        &self,
        hand: HandRoute,
        tools: Vec<Arc<dyn Tool>>,
        source: &str,
        context: ToolContext<'_>,
        observer: Option<&mut dyn CodeModeObserver>,
    ) -> CodeModeExecution {
        let Some(host) = hand.host else {
            return Self::failed(&disconnected(&hand.name));
        };
        let mut delivered = Delivered::new(observer);
        match host
            .execute_with_local_tools(source, context, tools, Some(&mut delivered))
            .await
        {
            Ok(execution) => {
                self.record(context.session_id(), Some(&hand.name), &execution);
                execution
            }
            Err(error) => Self::failed_after(&error, &delivered),
        }
    }

    async fn execute_routed(
        &self,
        source: &str,
        context: ToolContext<'_>,
        tools: Vec<Arc<dyn Tool>>,
        observer: Option<&mut dyn CodeModeObserver>,
    ) -> Result<CodeModeExecution, CodeModeHostError> {
        Ok(match self.ready_placement(context.session_id()).await {
            Placement::Local => Self::failed(&self.unselected()),
            Placement::Hand(hand) => {
                self.execute_on(hand, tools, source, context, observer)
                    .await
            }
        })
    }

    async fn wait_routed(
        &self,
        input: &str,
        context: ToolContext<'_>,
        observer: &mut dyn CodeModeObserver,
    ) -> Result<CodeModeExecution, CodeModeHostError> {
        let session_id = context.session_id();
        let places = self.wait_route(session_id);
        let remaining = places.len();
        let mut failure = self.unselected();
        let (mut lost, mut missing) = (None, None);
        let mut delivered = Delivered::new(Some(observer));
        for (index, place) in places.into_iter().enumerate() {
            let Some(name) = place else {
                continue;
            };
            let host = match self.connected(&name) {
                Ok(host) => host,
                Err(error) => {
                    failure = error;
                    continue;
                }
            };
            match host.wait_with_updates(input, context, &mut delivered).await {
                Ok(exec)
                    if Self::missing_cell(&exec) && (lost.is_some() || index + 1 < remaining) =>
                {
                    missing.get_or_insert(exec);
                }
                Ok(exec) => {
                    self.record(session_id, Some(&name), &exec);
                    return Ok(exec);
                }
                Err(error) => {
                    lost.get_or_insert(error);
                }
            }
        }
        Ok(match lost {
            Some(error) => Self::failed_after(&error, &delivered),
            None => missing.unwrap_or_else(|| Self::failed(&failure)),
        })
    }

    fn recovery_routes(
        &self,
        placement: Placement,
    ) -> (Vec<(Arc<str>, Arc<dyn CodeModeHost>)>, bool) {
        let mut routes = Vec::new();
        let mut uncertain = match placement {
            Placement::Hand(HandRoute {
                name,
                host: Some(host),
            }) => {
                routes.push((name, host));
                false
            }
            _ => true,
        };
        self.state.read(|state| {
            let has = |routes: &[(Arc<str>, Arc<dyn CodeModeHost>)], name: &Arc<str>| {
                routes.iter().any(|(q, _)| q == name)
            };
            if let Some(name) = &state.fallback
                && !has(&routes, name)
            {
                match state.executors.get(name) {
                    Some(host) => routes.push((Arc::clone(name), Arc::clone(host))),
                    None => uncertain = true,
                }
            }
            if let Some(name) = &state.default
                && !has(&routes, name)
                && !state.executors.contains_key(name)
            {
                uncertain = true;
            }
            for (name, host) in &state.executors {
                if host.runs_cells() && !has(&routes, name) {
                    routes.push((Arc::clone(name), Arc::clone(host)));
                }
            }
        });
        (routes, uncertain)
    }

    fn run_stop<'a>(
        &'a self,
        session_id: &'a str,
        turn: bool,
        mut observer: Option<&'a mut dyn CodeModeObserver>,
    ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        Box::pin(async move {
            let mut outcome = Ok(());
            for host in self.stoppable(session_id) {
                let res = match (turn, observer.as_deref_mut()) {
                    (true, Some(obs)) => host.cancel_turn_with_updates(session_id, obs).await,
                    (true, None) => host.cancel_turn(session_id).await,
                    (false, Some(obs)) => host.cancel_with_updates(session_id, obs).await,
                    (false, None) => host.cancel(session_id).await,
                };
                outcome = outcome.and(res);
            }
            self.settle_cells(session_id);
            outcome
        })
    }
}

impl CodeModeHost for CodeModeExecutors {
    fn notices<'a>(
        &'a self,
        session_id: &'a str,
        wait: std::time::Duration,
    ) -> HostFuture<'a, Result<JobNotices, CodeModeHostError>> {
        Box::pin(async move {
            match self.placement(session_id) {
                Placement::Hand(HandRoute {
                    host: Some(host), ..
                }) => host.notices(session_id, wait).await,
                _ => Ok(JobNotices::default()),
            }
        })
    }
    fn tool_mode(&self) -> EmbeddedToolMode {
        EmbeddedToolMode::CodeOnly
    }
    fn working_directory(&self, session_id: &str) -> Option<String> {
        self.placed_host(session_id)?.working_directory(session_id)
    }
    fn shell(&self, session_id: &str) -> Option<String> {
        self.placed_host(session_id)?.shell(session_id)
    }
    fn environment(&self, session_id: &str) -> Option<super::HandEnvironment> {
        self.placed_host(session_id)?.environment(session_id)
    }
    fn supports_cells(&self) -> bool {
        true
    }
    fn requires_hand(&self, session_id: &str) -> bool {
        matches!(
            self.read(session_id, |s| s.placement(session_id)),
            Placement::Hand(_)
        )
    }
    fn tool_definitions(&self, session_id: &str) -> Result<Vec<ToolDefinition>, CodeModeHostError> {
        match self.placement(session_id) {
            Placement::Hand(HandRoute {
                host: Some(host), ..
            }) => host.tool_definitions(session_id),
            Placement::Hand(HandRoute { name, host: None }) => Err(disconnected(&name)),
            Placement::Local => Ok(Vec::new()),
        }
    }
    fn execute<'a>(
        &'a self,
        source: &'a str,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        Box::pin(self.execute_routed(source, context, Vec::new(), None))
    }
    fn execute_with_updates<'a>(
        &'a self,
        source: &'a str,
        context: ToolContext<'a>,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        Box::pin(self.execute_routed(source, context, Vec::new(), Some(observer)))
    }
    fn execute_with_local_tools<'a>(
        &'a self,
        source: &'a str,
        context: ToolContext<'a>,
        tools: Vec<Arc<dyn Tool>>,
        observer: Option<&'a mut dyn CodeModeObserver>,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        Box::pin(self.execute_routed(source, context, tools, observer))
    }
    fn wait_with_updates<'a>(
        &'a self,
        input: &'a str,
        context: ToolContext<'a>,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        Box::pin(self.wait_routed(input, context, observer))
    }
    fn call<'a>(
        &'a self,
        name: &'a str,
        input: Value,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<ToolOutput, CodeModeHostError>> {
        Box::pin(async move {
            match self.ready_placement(context.session_id()).await {
                Placement::Local => Err(self.unselected()),
                Placement::Hand(hand) => Ok(self.call_on(&hand.name, name, input, context).await),
            }
        })
    }
    fn recover<'a>(
        &'a self,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<Option<CodeModeExecution>, CodeModeHostError>> {
        Box::pin(async move {
            let placement = self.ready_placement(context.session_id()).await;
            let (routes, mut uncertain) = self.recovery_routes(placement);
            let (mut refusal, mut unrecorded, mut non_unsent) = (None, None, None);
            for (name, host) in routes {
                match host.recover(context).await {
                    Ok(Some(execution)) => {
                        self.record(context.session_id(), Some(&name), &execution);
                        return Ok(Some(execution));
                    }
                    Ok(None) => uncertain = true,
                    Err(error) if error.is_unsent() => {
                        if crate::sim::mutated(crate::sim::Mutation::RecoverShortCircuitsUnsent) {
                            return Err(error);
                        }
                        if error.is_unrecorded() {
                            unrecorded.get_or_insert(error);
                        } else {
                            refusal.get_or_insert(error);
                        }
                    }
                    Err(error) => {
                        uncertain = true;
                        non_unsent.get_or_insert(error);
                    }
                }
            }
            if !uncertain {
                if let Some(error) = refusal
                    && !crate::sim::mutated(crate::sim::Mutation::CompositeRefusalReturnsUnknown)
                {
                    return Err(error);
                }
                if crate::sim::mutated(crate::sim::Mutation::CompositeMissReturnsUnsent)
                    && let Some(error) = unrecorded
                {
                    return Err(error);
                }
            }
            match non_unsent {
                Some(error) => Err(error),
                None => Ok(None),
            }
        })
    }
    fn adopt<'a>(
        &'a self,
        context: ToolContext<'a>,
        tools: Vec<Arc<dyn Tool>>,
    ) -> HostFuture<'a, ()> {
        Box::pin(async move {
            let hosts: Vec<_> = self.state.read(|s| {
                s.executors
                    .values()
                    .filter(|h| h.runs_cells())
                    .cloned()
                    .collect()
            });
            for host in hosts {
                host.adopt(context, tools.clone()).await;
            }
        })
    }
    fn recover_with_local_tools<'a>(
        &'a self,
        context: ToolContext<'a>,
        tools: Vec<Arc<dyn Tool>>,
    ) -> HostFuture<'a, Result<Option<CodeModeExecution>, CodeModeHostError>> {
        Box::pin(async move {
            self.ready_placement(context.session_id()).await;
            self.adopt(context, tools).await;
            self.recover(context).await
        })
    }
    fn bind_session(&self, session_id: &str, backend: &str) {
        self.state.update(|s| {
            s.sessions.entry(session_id.into()).or_default().backend = Some(backend.into());
        });
    }
    fn link_session(&self, session_id: &str, root_session_id: &str) {
        self.link(session_id, root_session_id);
    }
    fn begin_turn(&self, session_id: &str) {
        for host in self.touched(session_id) {
            host.begin_turn(session_id);
        }
    }
    fn detach_turn(
        &self,
        session_id: &str,
        observer: &mut (dyn FnMut(&str) -> Box<dyn CodeModeObserver> + Send),
    ) {
        for host in self.touched(session_id) {
            host.detach_turn(session_id, observer);
        }
    }
    fn preempt_turn<'a>(
        &'a self,
        session_id: &'a str,
    ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        Box::pin(async move {
            let mut outcome = Ok(());
            for host in self.touched(session_id) {
                outcome = outcome.and(host.preempt_turn(session_id).await);
            }
            outcome
        })
    }
    fn settle_preempt(&self, session_id: &str) {
        for host in self.touched(session_id) {
            host.settle_preempt(session_id);
        }
    }
    fn cancel_turn<'a>(
        &'a self,
        session_id: &'a str,
    ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        self.run_stop(session_id, true, None)
    }
    fn cancel_turn_with_updates<'a>(
        &'a self,
        session_id: &'a str,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        self.run_stop(session_id, true, Some(observer))
    }
    fn cancel_with_updates<'a>(
        &'a self,
        session_id: &'a str,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        self.run_stop(session_id, false, Some(observer))
    }
    fn cancel<'a>(&'a self, session_id: &'a str) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        self.run_stop(session_id, false, None)
    }
}
