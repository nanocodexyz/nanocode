use super::{
    PATCH_PREFIXES, ProcessRouteStore, RemoteMode, RemoteRunner, RemoteTool, RemoteTools, Runner,
    RunnerInfo, RunnerPool, RunnerProtocol, RunnerRouting, RunnerServerConfig, RunnerStatus,
};
use crate::{
    DynamicToolProvider, Tool, ToolContext, ToolDefinition, ToolExposure, ToolInput, ToolOutput,
    ToolResult, ToolSource, ToolsBuilder,
    host::RoutingCatalog,
    remote::{HandRoute, Placement},
};
use nanocode_sync::{Actor, Atom, future::BoxFuture};
use nanocode_tool_host::{
    CodeModeToolObservation, CodeModeToolPolicy, WorkspaceToolRouting,
    attachment::{RemoteRoute, RemoteRunnerCatalog, WorkspaceRouter},
    contract::{ToolError, ToolOutputBody, ToolOutputContent},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    any::Any,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Component, Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Duration,
};
type Policies = Arc<[Arc<dyn CodeModeToolPolicy>]>;
const PATH_KEYS: [&str; 5] = ["workdir", "cwd", "path", "file_path", "Path"];
struct RemoteCatalog(RemoteTools);
impl RemoteRunnerCatalog for RemoteCatalog {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn router(&self) -> Arc<dyn WorkspaceRouter> {
        Arc::new(AttachmentRouter)
    }
}
impl crate::RemoteRunnerTools for RemoteTools {
    fn namespace(&self) -> Option<Arc<str>> {
        self.iter().next().map(|t| Arc::from(t.namespace()))
    }
    fn advertised_workspace(&self) -> Option<PathBuf> {
        self.workspace().map(Path::to_path_buf)
    }
    fn into_catalog(self) -> Arc<dyn RemoteRunnerCatalog> {
        Arc::new(RemoteCatalog(self))
    }
}
impl ToolSource for RemoteTools {
    fn install(self, builder: ToolsBuilder) -> ToolsBuilder {
        self.into_iter().fold(builder, ToolsBuilder::tool)
    }
}
impl From<RunnerPool> for RunnerRouting {
    fn from(pool: RunnerPool) -> Self {
        let executors = pool.code_mode_executors();
        Self::new(Arc::new(pool), Arc::new(AttachmentRouter)).with_code_mode_executors(executors)
    }
}
#[derive(Clone)]
pub(crate) struct Route {
    pub tools: RemoteTools,
    pub workspace: PathBuf,
    pub mode: RemoteMode,
}
impl Route {
    fn namespace(&self) -> &str {
        self.tools.namespace()
    }
    fn remote(&self, name: &str) -> Option<RemoteTool> {
        self.tools.iter().find(|t| t.remote_name() == name).cloned()
    }
    fn mount(&self) -> PathBuf {
        PathBuf::from(format!("/{}", self.namespace()))
    }
    fn translate(&self, path: &Path) -> Option<String> {
        path.strip_prefix(self.mount())
            .ok()
            .map(|rel| self.workspace.join(rel).to_string_lossy().into_owned())
    }
}
fn collect_routes(base: &[Route], pool: Option<&RunnerPool>) -> Vec<Route> {
    let mut routes = base.to_vec();
    if let Some(pool) = pool {
        routes.extend(pool.routes());
    }
    routes
}
struct AttachmentRouter;
impl WorkspaceRouter for AttachmentRouter {
    fn catalog_revision(&self, pool: &RunnerRouting) -> Option<u64> {
        pool.pool()
            .downcast_ref::<RunnerPool>()
            .and_then(RunnerPool::catalog_revision)
    }
    fn route(
        &self,
        catalog: &mut RoutingCatalog<'_>,
        routes: &[RemoteRoute],
        store: Option<Arc<dyn ProcessRouteStore>>,
        pool: Option<&RunnerRouting>,
    ) {
        let pool = pool.map(|p| {
            p.pool()
                .downcast_ref::<RunnerPool>()
                .expect("runner routing is constructed only from RunnerPool")
                .clone()
        });
        let routes: Vec<Route> = routes
            .iter()
            .map(|r| Route {
                tools: r
                    .tools
                    .as_any()
                    .downcast_ref::<RemoteCatalog>()
                    .expect("remote routes are constructed only from RemoteTools")
                    .0
                    .clone(),
                workspace: r.workspace.clone(),
                mode: r.mode,
            })
            .collect();
        if let Some(pool) = &pool {
            catalog.add(
                Arc::new(pool.code_mode_executors().tool()),
                ToolExposure::CodeModeOnly,
            );
            if pool.model_management_enabled() {
                catalog.add(
                    Arc::new(RunnerManagement { pool: pool.clone() }),
                    ToolExposure::CodeModeOnly,
                );
            }
        }
        let local_names = catalog.names();
        let providers = catalog.providers().to_vec();
        let policies: Policies = catalog.policies().into();
        for remote in routes.iter().flat_map(|r| r.tools.iter()) {
            let definition = remote.native_definition();
            if !catalog.contains(definition.name()) {
                catalog.add(
                    Arc::new(RemoteOnlyTool {
                        definition,
                        providers: providers.clone(),
                    }),
                    ToolExposure::CodeModeOnly,
                );
            }
        }
        let known = collect_routes(&routes, pool.as_ref());
        let guidance = Arc::new(RoutingGuidance::new(&policies, &known, &local_names));
        let routes = Arc::new(routes);
        catalog.add_policy(Arc::new(AdvertisedProcessSessions {
            local: Arc::clone(&policies),
            routes: Arc::clone(&routes),
            pool: pool.clone(),
        }));
        let sessions = Arc::new(ProcessRoutes::new(store));
        catalog.wrap(|tool, def| {
            let name = def.name();
            let routing = classify(&policies, &known, name);
            let pool_only = matches!(
                routing,
                Some(WorkspaceToolRouting::Shell | WorkspaceToolRouting::File)
            );
            let routed = routing.is_some_and(|_| pool.is_some() || !pool_only)
                || (pool.is_some() && name.starts_with("mcp__"))
                || routes
                    .iter()
                    .any(|r| r.tools.iter().any(|t| t.remote_name() == name));
            routed.then(|| {
                Arc::new(RoutedTool {
                    local: Arc::clone(tool),
                    local_desktop: local_names.contains(name)
                        || providers.iter().any(|p| p.contains(name)),
                    routes: Arc::clone(&routes),
                    pool: pool.clone(),
                    sessions: Arc::clone(&sessions),
                    routing,
                    guidance: Arc::clone(&guidance),
                }) as Arc<dyn Tool>
            })
        });
        if let Some(pool) = pool {
            catalog.insert_provider_first(Arc::new(RunnerProvider {
                pool,
                routes,
                sessions,
                providers: catalog.providers().to_vec(),
                policies,
                local_names,
            }));
        }
    }
}
struct RoutingGuidance {
    process_input: Option<Box<str>>,
    patch: Option<Box<str>>,
}
impl RoutingGuidance {
    fn new(
        policies: &[Arc<dyn CodeModeToolPolicy>],
        routes: &[Route],
        local: &HashSet<Box<str>>,
    ) -> Self {
        let names: BTreeSet<&str> = local
            .iter()
            .map(AsRef::as_ref)
            .chain(
                routes
                    .iter()
                    .flat_map(|r| r.tools.iter().map(RemoteTool::remote_name)),
            )
            .collect();
        let find = |wanted| {
            names
                .iter()
                .find(|n| classify(policies, routes, n) == Some(wanted))
                .map(|n| Box::from(*n))
        };
        Self {
            process_input: find(WorkspaceToolRouting::ProcessInput),
            patch: find(WorkspaceToolRouting::Patch),
        }
    }
}
fn classify(
    policies: &[Arc<dyn CodeModeToolPolicy>],
    routes: &[Route],
    name: &str,
) -> Option<WorkspaceToolRouting> {
    policies
        .iter()
        .find_map(|p| p.workspace_routing(name))
        .or_else(|| {
            routes
                .iter()
                .flat_map(|r| r.tools.iter())
                .find(|t| t.remote_name() == name)
                .and_then(RemoteTool::routing)
        })
}
const fn keeps_own_paths(routing: Option<WorkspaceToolRouting>) -> bool {
    matches!(
        routing,
        Some(
            WorkspaceToolRouting::ProcessStart
                | WorkspaceToolRouting::ProcessInput
                | WorkspaceToolRouting::Path
                | WorkspaceToolRouting::Patch
        )
    )
}
fn cua(name: &str) -> bool {
    matches!(
        name,
        "desktop" | "desktop_interrupt" | "mcp__cua_repl__js" | "mcp__cua_repl__js_reset"
    )
}
fn normalize(path: &Path) -> Result<PathBuf, ToolError> {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if path.is_absolute() {
                    return Err("workdir traverses above its root".into());
                } else {
                    out.push("..");
                }
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    Ok(out)
}
struct AdvertisedProcessSessions {
    local: Policies,
    routes: Arc<Vec<Route>>,
    pool: Option<RunnerPool>,
}
impl CodeModeToolPolicy for AdvertisedProcessSessions {
    fn append_observation_content(
        &self,
        calls: &[CodeModeToolObservation<'_>],
        content: &mut Vec<ToolOutputContent>,
    ) {
        let routes = collect_routes(&self.routes, self.pool.as_ref());
        let advertised = |name: &str| {
            if self
                .local
                .iter()
                .any(|p| p.workspace_routing(name).is_some())
            {
                return None;
            }
            routes
                .iter()
                .flat_map(|r| r.tools.iter())
                .find(|t| t.remote_name() == name)
                .and_then(RemoteTool::routing)
        };
        let mut running = BTreeMap::new();
        for obs in calls {
            let call = obs.call;
            match advertised(&call.name) {
                Some(WorkspaceToolRouting::ProcessInput) => {
                    if let Some(id) = call.input.get("session_id").and_then(Value::as_i64) {
                        running.remove(&id);
                    }
                }
                Some(WorkspaceToolRouting::ProcessStart) => {}
                _ => continue,
            }
            if let Some(id) = obs.process_trace.and_then(|t| t.session_id).or_else(|| {
                call.structured_result
                    .get("session_id")
                    .and_then(Value::as_i64)
            }) {
                running.insert(id, call.name.as_str());
            }
        }
        for (id, origin) in running {
            let mentioned = content.iter().any(|item| match item {
                ToolOutputContent::InputText { text } => serde_json::from_str::<Value>(text)
                    .is_ok_and(|v| {
                        v.as_i64() == Some(id)
                            || v.get("session_id").and_then(Value::as_i64) == Some(id)
                    }),
                _ => false,
            });
            if mentioned {
                continue;
            }
            let input = if advertised(origin) == Some(WorkspaceToolRouting::ProcessInput) {
                Some(origin)
            } else {
                let inputs: BTreeSet<_> = routes
                    .iter()
                    .filter(|r| r.tools.iter().any(|t| t.remote_name() == origin))
                    .flat_map(|r| r.tools.iter())
                    .map(RemoteTool::remote_name)
                    .filter(|n| advertised(n) == Some(WorkspaceToolRouting::ProcessInput))
                    .collect();
                (inputs.len() == 1)
                    .then(|| inputs.into_iter().next())
                    .flatten()
            };
            content.push(ToolOutputContent::InputText {
                text: match input {
                    Some(i) => format!("Nested process is still running with session ID {id}. Resume it with tools.{i}({{ session_id: {id} }})."),
                    None => format!("Nested process is still running with session ID {id}."),
                },
            });
        }
    }
}
struct RemoteOnlyTool {
    definition: ToolDefinition,
    providers: Vec<Arc<dyn DynamicToolProvider>>,
}
impl Tool for RemoteOnlyTool {
    fn definition(&self) -> ToolDefinition {
        self.definition.clone()
    }
    fn supports_parallel_tool_calls(&self) -> bool {
        let name = self.definition.name();
        self.providers
            .iter()
            .find(|p| p.contains(name))
            .is_some_and(|p| p.supports_parallel_tool_calls(name))
    }
    fn execute<'a, 'b, 'r>(
        &'a self,
        input: ToolInput,
        context: ToolContext<'b>,
    ) -> BoxFuture<'r, ToolResult>
    where
        'a: 'r,
        'b: 'r,
        Self: 'r,
    {
        Box::pin(async move {
            let Ok(raw) = input.function_str() else {
                return Err("dynamic provider requires object arguments".into());
            };
            let value: Value = serde_json::from_str(raw)?;
            let name = self.definition.name();
            for p in &self.providers {
                if let Some(output) = p.execute(name, value.clone(), context).await {
                    return Ok(output);
                }
            }
            Err(format!(
                "local workspace does not provide `{name}`; select an attached runner workdir"
            )
            .into())
        })
    }
}
struct RoutedTool {
    local: Arc<dyn Tool>,
    routes: Arc<Vec<Route>>,
    pool: Option<RunnerPool>,
    sessions: Arc<ProcessRoutes>,
    local_desktop: bool,
    routing: Option<WorkspaceToolRouting>,
    guidance: Arc<RoutingGuidance>,
}
impl RoutedTool {
    fn snapshot(&self) -> Vec<Route> {
        collect_routes(&self.routes, self.pool.as_ref())
    }
    async fn check_mount(
        &self,
        path: &Path,
        routes: &[Route],
        session_id: &str,
    ) -> Result<(), ToolError> {
        if routes.iter().any(|r| path.starts_with(r.mount())) {
            return Ok(());
        }
        if let Some(name) = self.sessions.known_mount(session_id, path).await? {
            return Err(format!(
                "runner mount `/{name}` is unavailable; attach that runner before using it"
            )
            .into());
        }
        Ok(())
    }
    async fn execute_routes(
        &self,
        input: ToolInput,
        context: ToolContext<'_>,
        routes: Vec<Route>,
    ) -> ToolResult {
        if let Some(pool) = &self.pool {
            self.sessions
                .remember_mounts(context.session_id(), &pool.reserved_mounts())
                .await?;
            if let Some(name) = pool.replacement()
                && !routes.iter().any(|r| r.namespace() == name)
            {
                return Err(format!("replacement runner `{name}` is unavailable").into());
            }
        }
        let def = self.local.definition();
        let name = def.name();
        let mut selected = routes.iter().position(|r| r.mode == RemoteMode::Replace);
        let mut requested = None;
        let input = match input.into_owned() {
            ToolInput::Function(raw) => {
                let mut value: Value = serde_json::from_str(raw.get())?;
                let mut translated = None;
                if cua(name) {
                    let workdir = value
                        .get("workdir")
                        .and_then(Value::as_str)
                        .ok_or("CUA requires an explicit workdir selecting an attached desktop")?;
                    let path = normalize(Path::new(workdir))?;
                    selected = routes.iter().position(|r| path.starts_with(r.mount()));
                    let inspect = name == "mcp__cua_repl__js"
                        && value.as_object().is_some_and(|o| o.len() == 1);
                    if let Some(idx) = selected {
                        let remote = routes[idx].remote(name).ok_or_else(|| {
                            format!("selected root `{workdir}` has no desktop providing `{name}`")
                        })?;
                        if inspect {
                            let tools: Vec<_> = routes[idx]
                                .tools
                                .iter()
                                .filter(|t| cua(t.remote_name()))
                                .map(RemoteTool::native_definition)
                                .collect();
                            return Ok(ToolOutput::json(&json!({"workdir": workdir, "tools": tools}))
                                .with_structured_result(json!({"workdir": workdir, "definition": remote.native_definition()})));
                        }
                    } else {
                        self.check_mount(&path, &routes, context.session_id())
                            .await?;
                        if !self.local_desktop
                            || routes.iter().any(|r| r.mode == RemoteMode::Replace)
                        {
                            return Err(format!(
                                "selected root `{workdir}` has no attached desktop"
                            )
                            .into());
                        }
                        if inspect {
                            return Ok(ToolOutput::json(
                                &json!({"workdir": workdir, "definition": self.local.definition()}),
                            ));
                        }
                    }
                }
                if self.routing == Some(WorkspaceToolRouting::ProcessInput) {
                    if let Some(session) = value.get("session_id").and_then(Value::as_i64) {
                        let stored = self
                            .sessions
                            .get(context.session_id(), i32::try_from(session)?)
                            .await?;
                        selected = if let Some(ns) = &stored.namespace {
                            let idx = routes
                                .iter()
                                .position(|r| r.namespace() == &**ns)
                                .ok_or("process runner is no longer attached")?;
                            if routes[idx].remote(name).and_then(|t| t.runtime_id())
                                != stored.runtime_id
                            {
                                return Err("process session belongs to a restarted runner".into());
                            }
                            Some(idx)
                        } else {
                            if stored.runtime_id.as_deref() != Some(self.sessions.runtime_id()) {
                                return Err(
                                    "local process session belongs to a previous SDK runtime"
                                        .into(),
                                );
                            }
                            None
                        };
                        requested = Some((session, stored.original));
                        value["session_id"] = stored.original.into();
                    }
                } else {
                    let key = PATH_KEYS
                        .into_iter()
                        .find(|k| value.get(k).is_some())
                        .unwrap_or("workdir");
                    if let Some(path) = value.get(key).and_then(Value::as_str) {
                        let path = normalize(Path::new(path))?;
                        self.check_mount(&path, &routes, context.session_id())
                            .await?;
                        if let Some((idx, mapped)) = routes
                            .iter()
                            .enumerate()
                            .find_map(|(i, r)| Some((i, r.translate(&path)?)))
                        {
                            selected = Some(idx);
                            translated = Some(key);
                            value[key] = mapped.into();
                        }
                    }
                }
                if let Some(idx) = selected {
                    for key in ["path", "file_path", "Path"] {
                        if translated != Some(key)
                            && let Some(path) = value.get(key).and_then(Value::as_str)
                            && let Some(mapped) =
                                routes[idx].translate(&normalize(Path::new(path))?)
                        {
                            value[key] = mapped.into();
                        }
                    }
                }
                if self.routing == Some(WorkspaceToolRouting::Shell)
                    && let Some(workdir) = value.get("workdir").and_then(Value::as_str)
                    && let Some(cmd) = value.get("command").and_then(Value::as_str)
                {
                    value["command"] =
                        format!("cd '{}' && {cmd}", workdir.replace('\'', "'\\''")).into();
                }
                if !keeps_own_paths(self.routing)
                    && let Some(obj) = value.as_object_mut()
                {
                    obj.remove("workdir");
                }
                ToolInput::Function(serde_json::value::to_raw_value(&value)?)
            }
            ToolInput::SharedFunction(_) => unreachable!("into_owned copies shared arguments"),
            ToolInput::Freeform(mut patch) => {
                let mut machine = None;
                for line in patch.lines() {
                    if let Some((_, path)) = PATCH_PREFIXES
                        .iter()
                        .find_map(|p| Some((p, line.strip_prefix(p)?)))
                    {
                        let path = normalize(Path::new(path))?;
                        self.check_mount(&path, &routes, context.session_id())
                            .await?;
                        let route = routes
                            .iter()
                            .position(|r| path.starts_with(r.mount()))
                            .or(selected);
                        if machine.is_some_and(|prev| prev != route) {
                            return Err("a patch cannot span local and remote workspaces".into());
                        }
                        machine = Some(route);
                    }
                }
                selected = machine.unwrap_or(selected);
                if let Some(idx) = selected {
                    patch = patch
                        .lines()
                        .map(|line| {
                            if let Some((prefix, path)) = PATCH_PREFIXES
                                .iter()
                                .find_map(|p| Some((p, line.strip_prefix(p)?)))
                                && let Ok(norm) = normalize(Path::new(path))
                                && let Some(mapped) = routes[idx].translate(&norm)
                            {
                                return format!("{prefix}{mapped}");
                            }
                            line.to_owned()
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                }
                ToolInput::Freeform(patch)
            }
        };
        let (mut output, runtime_id) = if let Some(idx) = selected {
            routes[idx]
                .remote(name)
                .ok_or_else(|| format!("remote runner does not provide {name}"))?
                .execute_with_runtime(input, context)
                .await?
        } else {
            (self.local.execute(input, context).await?, None)
        };
        if let Some((session, orig)) = requested
            && let ToolOutputBody::Text(text) = &output.output
            && *text == format!("write_stdin failed: Unknown process id {orig}")
        {
            output.output =
                ToolOutputBody::Text(format!("write_stdin failed: Unknown process id {session}"));
        }
        if matches!(
            self.routing,
            Some(WorkspaceToolRouting::ProcessStart | WorkspaceToolRouting::ProcessInput)
        ) {
            let mut result = output.structured_result();
            if let Some(original) = result.get("session_id").and_then(Value::as_i64) {
                let mapping = SessionMapping {
                    original,
                    namespace: selected.map(|i| routes[i].namespace().into()),
                    runtime_id: if selected.is_some() {
                        runtime_id
                    } else {
                        Some(self.sessions.runtime_id().into())
                    },
                };
                let id = self.sessions.insert(context.session_id(), mapping).await?;
                result["session_id"] = id.into();
                if let Some(t) = output.process_trace().copied() {
                    output = output.with_process_trace(
                        t.exit_code,
                        Some(i64::from(id)),
                        t.original_token_count,
                        t.output_bytes,
                        t.wall_time_seconds,
                    );
                }
                output = output.with_structured_result(result.clone());
                let needle = format!("Process running with session ID {original}\n");
                output.output = match &output.output {
                    ToolOutputBody::Text(text) if text.contains(&needle) => {
                        ToolOutputBody::Text(text.replacen(
                            &needle,
                            &format!("Process running with session ID {id}\n"),
                            1,
                        ))
                    }
                    _ => ToolOutputBody::Text(result.to_string()),
                };
            }
        }
        Ok(output)
    }
}
impl Tool for RoutedTool {
    fn definition(&self) -> ToolDefinition {
        let mut def = self.local.definition();
        let name = def.name().to_owned();
        if self.pool.is_none() {
            let default_loc = if self.routes.iter().any(|r| r.mode == RemoteMode::Replace) {
                "on the replacement runner"
            } else {
                "locally"
            };
            let mounts = self
                .routes
                .iter()
                .map(|r| format!("{} -> {}", r.mount().display(), r.workspace.display()))
                .collect::<Vec<_>>()
                .join(", ");
            let mut guidance = format!(
                " Workspace routing: default cwd executes {default_loc}. Remote mounts: {mounts}. Paths under a mount map to its workspace."
            );
            if let Some(n) = &self.guidance.process_input {
                guidance.push_str(&format!(" {n} routes by the returned session_id."));
            }
            if let Some(n) = &self.guidance.patch {
                guidance.push_str(&format!(
                    " {n} routes by absolute file paths; do not mix machines in one patch."
                ));
            }
            if let ToolDefinition::Function { description, .. }
            | ToolDefinition::Custom { description, .. } = &mut def
            {
                *description = format!("{description}{guidance}").into();
            }
        }
        let cua_tool = cua(&name);
        let workdir = !keeps_own_paths(self.routing) && (cua_tool || !self.snapshot().is_empty());
        if let ToolDefinition::Function { parameters, .. } = &mut def
            && (workdir || cua_tool)
        {
            let mut schema = parameters.as_value().clone();
            if let Some(obj) = schema.as_object_mut() {
                if workdir
                    && let Some(props) = obj
                        .entry("properties")
                        .or_insert_with(|| json!({}))
                        .as_object_mut()
                {
                    props.insert(
                        "workdir".into(),
                        json!({"type": "string", "description": "Logical workspace root selecting the local host or a remote runner."}),
                    );
                }
                if cua_tool {
                    if let Some(req) = obj
                        .entry("required")
                        .or_insert_with(|| json!([]))
                        .as_array_mut()
                        && !req.iter().any(|f| f == "workdir")
                    {
                        req.push("workdir".into());
                    }
                    if name == "mcp__cua_repl__js" {
                        obj.insert("required".into(), json!(["workdir"]));
                    }
                }
            }
            *parameters = schema.into();
        }
        def
    }
    fn supports_parallel_tool_calls(&self) -> bool {
        let name = self.local.definition().name().to_owned();
        self.pool.is_none()
            && self.local.supports_parallel_tool_calls()
            && self
                .routes
                .iter()
                .filter_map(|r| r.remote(&name))
                .all(|t| t.supports_parallel_tool_calls())
    }
    fn end_turn<'a, 'b, 'c, 'd, 'r>(
        &'a self,
        session_id: &'b str,
        turn_id: &'c str,
        hook: &'d str,
    ) -> BoxFuture<'r, Result<(), ToolError>>
    where
        'a: 'r,
        'b: 'r,
        'c: 'r,
        'd: 'r,
        Self: 'r,
    {
        Box::pin(async move {
            self.local.end_turn(session_id, turn_id, hook).await?;
            let name = self.local.definition().name().to_owned();
            for remote in self.snapshot().iter().filter_map(|r| r.remote(&name)) {
                remote.end_turn(session_id, turn_id, hook).await?;
            }
            Ok(())
        })
    }
    fn execute<'a, 'b, 'r>(
        &'a self,
        input: ToolInput,
        context: ToolContext<'b>,
    ) -> BoxFuture<'r, ToolResult>
    where
        'a: 'r,
        'b: 'r,
        Self: 'r,
    {
        Box::pin(async move { self.execute_routes(input, context, self.snapshot()).await })
    }
}
struct RunnerProvider {
    pool: RunnerPool,
    routes: Arc<Vec<Route>>,
    sessions: Arc<ProcessRoutes>,
    providers: Vec<Arc<dyn DynamicToolProvider>>,
    policies: Policies,
    local_names: HashSet<Box<str>>,
}
struct Snapshot {
    pool: Vec<Route>,
    effective: Vec<Route>,
    guidance: Arc<RoutingGuidance>,
}
impl RunnerProvider {
    fn snapshot(&self) -> Snapshot {
        let pool = self.pool.routes();
        let mut effective = self.routes.as_ref().clone();
        effective.extend(pool.iter().cloned());
        let guidance = Arc::new(RoutingGuidance::new(
            &self.policies,
            &effective,
            &self.local_names,
        ));
        Snapshot {
            pool,
            effective,
            guidance,
        }
    }
    fn definition(&self, s: &Snapshot, name: &str) -> Option<ToolDefinition> {
        self.providers
            .iter()
            .filter(|p| p.contains(name))
            .flat_map(|p| p.available_definitions())
            .find(|d| d.name() == name)
            .or_else(|| {
                s.pool
                    .iter()
                    .flat_map(|r| r.tools.iter())
                    .find(|t| t.remote_name() == name)
                    .map(RemoteTool::native_definition)
            })
    }
    fn local_provider(&self, s: &Snapshot, name: &str) -> Option<&Arc<dyn DynamicToolProvider>> {
        if cua(name)
            || self.pool.replacement().is_some()
            || classify(&self.policies, &s.effective, name).is_some()
            || s.effective.iter().any(|r| r.mode == RemoteMode::Replace)
        {
            return None;
        }
        self.providers.iter().find(|p| p.contains(name))
    }
    fn routed(&self, definition: ToolDefinition, s: &Snapshot) -> RoutedTool {
        RoutedTool {
            local_desktop: self.providers.iter().any(|p| p.contains(definition.name())),
            routing: classify(&self.policies, &s.effective, definition.name()),
            local: Arc::new(RemoteOnlyTool {
                definition,
                providers: self.providers.clone(),
            }),
            routes: self.routes.clone(),
            pool: Some(self.pool.clone()),
            sessions: self.sessions.clone(),
            guidance: Arc::clone(&s.guidance),
        }
    }
}
impl DynamicToolProvider for RunnerProvider {
    fn model_catalog_visible(&self) -> bool {
        false
    }
    fn contains(&self, name: &str) -> bool {
        self.providers.iter().any(|p| p.contains(name))
            || self
                .pool
                .routes()
                .iter()
                .any(|r| r.tools.iter().any(|t| t.remote_name() == name))
    }
    fn available_definitions(&self) -> Vec<ToolDefinition> {
        let s = self.snapshot();
        let mut seen = HashSet::new();
        self.providers
            .iter()
            .flat_map(|p| p.available_definitions())
            .chain(
                s.pool
                    .iter()
                    .flat_map(|r| r.tools.iter().map(RemoteTool::native_definition)),
            )
            .filter(|d| seen.insert(d.name().to_owned()))
            .map(|d| self.routed(d, &s).definition())
            .collect()
    }
    fn execute<'a, 'b, 'c, 'r>(
        &'a self,
        name: &'b str,
        input: Value,
        context: ToolContext<'c>,
    ) -> BoxFuture<'r, Option<ToolOutput>>
    where
        'a: 'r,
        'b: 'r,
        'c: 'r,
        Self: 'r,
    {
        Box::pin(async move {
            let s = self.snapshot();
            let routed = self.routed(self.definition(&s, name)?, &s);
            let res = match serde_json::value::to_raw_value(&input) {
                Ok(raw) => {
                    routed
                        .execute_routes(ToolInput::Function(raw), context, s.effective)
                        .await
                }
                Err(e) => Err(e.into()),
            };
            Some(res.unwrap_or_else(|e| ToolOutput::error(e.to_string())))
        })
    }
    fn resumes(&self, name: &str) -> bool {
        self.local_provider(&self.snapshot(), name)
            .is_some_and(|p| p.resumes(name))
    }
    fn recover<'a, 'b, 'c, 'r>(
        &'a self,
        name: &'b str,
        mut input: Value,
        context: ToolContext<'c>,
    ) -> BoxFuture<'r, Option<ToolOutput>>
    where
        'a: 'r,
        'b: 'r,
        'c: 'r,
        Self: 'r,
    {
        Box::pin(async move {
            let s = self.snapshot();
            let provider = self.local_provider(&s, name)?;
            let key = PATH_KEYS.into_iter().find(|k| input.get(k).is_some());
            if let Some(path) = key.and_then(|k| input.get(k)).and_then(Value::as_str) {
                let path = normalize(Path::new(path)).ok()?;
                if s.effective.iter().any(|r| path.starts_with(r.mount())) {
                    return None;
                }
            }
            if let Some(obj) = input.as_object_mut() {
                obj.remove("workdir");
            }
            provider.recover(name, input, context).await
        })
    }
}
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
struct SessionMapping {
    original: i64,
    namespace: Option<Box<str>>,
    runtime_id: Option<Box<str>>,
}
#[derive(Default, Serialize, Deserialize)]
struct RouteSession {
    next_id: i32,
    handles: HashMap<i32, SessionMapping>,
    #[serde(default)]
    mounts: HashSet<String>,
}
struct RouteOwner {
    session_id: String,
    store: Option<Arc<dyn ProcessRouteStore>>,
    state: Option<RouteSession>,
}
impl RouteOwner {
    async fn load(&mut self) -> Result<&mut RouteSession, ToolError> {
        if self.state.is_none() {
            let state: RouteSession = match &self.store {
                Some(store) => store
                    .load(&self.session_id)
                    .await?
                    .map(serde_json::from_value)
                    .transpose()?
                    .unwrap_or_default(),
                None => RouteSession::default(),
            };
            if state.next_id < 0
                || state.mounts.iter().any(|n| RemoteRunner::new(n).is_err())
                || state.handles.iter().any(|(id, m)| {
                    *id <= 0
                        || *id > state.next_id
                        || m.runtime_id.as_deref().is_none_or(str::is_empty)
                        || m.namespace.as_deref().is_some_and(str::is_empty)
                })
            {
                return Err("invalid persisted process route journal".into());
            }
            self.state = Some(state);
        }
        self.state
            .as_mut()
            .ok_or_else(|| "process route session missing".into())
    }
}
struct ProcessRoutes {
    sessions: Atom<HashMap<String, Actor<RouteOwner>>>,
    store: Option<Arc<dyn ProcessRouteStore>>,
    runtime_id: OnceLock<Box<str>>,
}
impl ProcessRoutes {
    fn new(store: Option<Arc<dyn ProcessRouteStore>>) -> Self {
        Self {
            sessions: Atom::default(),
            store,
            runtime_id: OnceLock::new(),
        }
    }
    fn runtime_id(&self) -> &str {
        self.runtime_id
            .get_or_init(|| nanocode_platform::uuid_v4().to_string().into())
    }
    async fn with_session<R: Send + 'static>(
        &self,
        session_id: &str,
        f: impl FnOnce(&mut RouteOwner) -> BoxFuture<'_, Result<R, ToolError>> + Send + 'static,
    ) -> Result<R, ToolError> {
        let actor = match self.sessions.read(|s| s.get(session_id).cloned()) {
            Some(a) => a,
            None => {
                let a = Actor::spawn(RouteOwner {
                    session_id: session_id.to_owned(),
                    store: self.store.clone(),
                    state: None,
                })?;
                self.sessions.update(|s| {
                    s.entry(session_id.to_owned())
                        .or_insert_with(|| a.clone())
                        .clone()
                })
            }
        };
        actor
            .run(f)
            .await
            .map_err(|_| "process route session stopped")?
    }
    async fn remember_mounts(&self, session_id: &str, mounts: &[String]) -> Result<(), ToolError> {
        let mounts = mounts.to_vec();
        self.with_session(session_id, move |owner| {
            Box::pin(async move {
                let state = owner.load().await?;
                let added: Vec<_> = mounts
                    .into_iter()
                    .filter(|m| !state.mounts.contains(m))
                    .collect();
                if !added.is_empty() {
                    state.mounts.extend(added.iter().cloned());
                    let val = serde_json::to_value(&*state)?;
                    if let Some(store) = &owner.store
                        && let Err(e) = store.save(&owner.session_id, val).await
                    {
                        for m in &added {
                            owner.state.as_mut().expect("loaded").mounts.remove(m);
                        }
                        return Err(e);
                    }
                }
                Ok(())
            })
        })
        .await
    }
    async fn known_mount(
        &self,
        session_id: &str,
        path: &Path,
    ) -> Result<Option<String>, ToolError> {
        let path = path.to_path_buf();
        self.with_session(session_id, move |owner| {
            Box::pin(async move {
                let state = owner.load().await?;
                Ok(state
                    .mounts
                    .iter()
                    .map(String::as_str)
                    .chain(
                        state
                            .handles
                            .values()
                            .filter_map(|m| m.namespace.as_deref()),
                    )
                    .find(|n| path.starts_with(format!("/{n}")))
                    .map(str::to_owned))
            })
        })
        .await
    }
    async fn get(&self, session_id: &str, id: i32) -> Result<SessionMapping, ToolError> {
        self.with_session(session_id, move |owner| {
            Box::pin(async move {
                owner
                    .load()
                    .await?
                    .handles
                    .get(&id)
                    .cloned()
                    .ok_or_else(|| format!("write_stdin failed: Unknown process id {id}").into())
            })
        })
        .await
    }
    async fn insert(&self, session_id: &str, mapping: SessionMapping) -> Result<i32, ToolError> {
        self.with_session(session_id, move |owner| {
            Box::pin(async move {
                let state = owner.load().await?;
                if let Some((id, _)) = state.handles.iter().find(|(_, e)| **e == mapping) {
                    return Ok(*id);
                }
                let id = state
                    .next_id
                    .checked_add(1)
                    .ok_or("process identifier space exhausted")?;
                state.handles.insert(id, mapping);
                state.next_id = id;
                let val = serde_json::to_value(&*state)?;
                if let Some(store) = &owner.store
                    && let Err(e) = store.save(&owner.session_id, val).await
                {
                    owner.state.as_mut().expect("loaded").handles.remove(&id);
                    return Err(format!(
                        "process executed but its route could not be persisted: {e}"
                    )
                    .into());
                }
                Ok(id)
            })
        })
        .await
    }
}
struct RunnerManagement {
    pool: RunnerPool,
}
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum MgmtRequest {
    List {},
    Connect {
        url: String,
        token: String,
        name: Option<String>,
        mode: Option<MgmtMode>,
        call_timeout_ms: Option<u64>,
    },
    Listen {
        address: String,
        token: Option<String>,
        mode: Option<MgmtMode>,
        call_timeout_ms: Option<u64>,
    },
    Disconnect {
        name: String,
    },
    StopListening {},
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum MgmtMode {
    Alongside,
    Replace,
}
impl Tool for RunnerManagement {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::function(
            "runners",
            "Manage hands, whole machines shared by all agents; legacy tool runners mount at /name instead. action=list shows hands, listeners and where this session's exec cells run. action=connect requires url and token and connects a hand; inside exec, any tool call runs there when its arguments include hand: \"<name>\", so one script can reach several hands, for example with Promise.all. mode=replace also runs the exec cells of every session without its own selection on that hand. action=listen requires address, accepts hands that dial in, and returns an endpoint and credential to give them; call it only when the user requests a listener. action=disconnect requires name; later calls to that hand fail without running, and sessions whose exec cells ran there return to this machine. action=stop_listening stops all listeners. Hands are announced in conversation messages; tool definitions stay unchanged. Credentials are excluded from list/connect outputs. call_timeout_ms is an optional caller deadline policy, in positive whole milliseconds.",
            nanocode_tools::json_schema!({
                "type":"object",
                "properties":{
                    "action":{"type":"string","enum":["list","connect","listen","disconnect","stop_listening"]},
                    "url":{"type":"string"},"token":{"type":"string"},"name":{"type":"string"},
                    "address":{"type":"string"},"mode":{"type":"string","enum":["alongside","replace"]},
                    "call_timeout_ms":{"type":"integer","minimum":1}
                },
                "required":["action"],"additionalProperties":false
            }),
        )
    }
    fn execute<'a, 'b, 'r>(
        &'a self,
        input: ToolInput,
        context: ToolContext<'b>,
    ) -> BoxFuture<'r, ToolResult>
    where
        'a: 'r,
        'b: 'r,
        Self: 'r,
    {
        Box::pin(async move {
            let session = context.session_id();
            let result = match input.decode_json::<MgmtRequest>()? {
                MgmtRequest::List {} => json!({
                    "runners": self.pool.list().into_iter().map(runner_info_json).collect::<Vec<_>>(),
                    "listeners": self.pool.servers().iter().map(|s| json!({"url": s.endpoint(), "token": "[REDACTED]"})).collect::<Vec<_>>(),
                    "code_mode": self.placement(session),
                }),
                MgmtRequest::Connect {
                    url,
                    token,
                    name,
                    mode,
                    call_timeout_ms,
                } => {
                    let mut cfg = Runner::connect(url).token(token);
                    if let Some(n) = name {
                        cfg = cfg.name(n);
                    }
                    if matches!(mode, Some(MgmtMode::Replace)) {
                        cfg = cfg.replace();
                    }
                    if let Some(ms) = call_timeout_ms {
                        cfg = cfg.call_timeout(Duration::from_millis(ms));
                    }
                    let connected = self.pool.connect(cfg).await?.info();
                    let cm = connected.protocol == RunnerProtocol::CodeMode;
                    let mut res = runner_info_json(connected);
                    if cm {
                        res["code_mode"] = self.placement(session);
                    }
                    res
                }
                MgmtRequest::Listen {
                    address,
                    token,
                    mode,
                    call_timeout_ms,
                } => {
                    let mut cfg =
                        RunnerServerConfig::listen(address).session(context.root_session_id());
                    if let Some(t) = token {
                        cfg = cfg.token(t);
                    }
                    if matches!(mode, Some(MgmtMode::Replace)) {
                        cfg = cfg.replace();
                    }
                    if let Some(ms) = call_timeout_ms {
                        cfg = cfg.call_timeout(Duration::from_millis(ms));
                    }
                    let server = self.pool.listen(cfg).await?;
                    json!({"url": server.endpoint(), "token": server.token(), "instruction": "Give this endpoint and credential to the hand, for example `nanocode hand URL` with NANOCODE_RUNNER_TOKEN set to the credential."})
                }
                MgmtRequest::Disconnect { name } => {
                    self.pool.disconnect(&name).await?;
                    json!({"name": name, "status": "disconnected"})
                }
                MgmtRequest::StopListening {} => {
                    for s in self.pool.servers() {
                        s.stop().await?;
                    }
                    json!({"status": "stopped_listening"})
                }
            };
            Ok(ToolOutput::json(&result).with_structured_result(result))
        })
    }
}
impl RunnerManagement {
    fn placement(&self, session: &str) -> Value {
        match self.pool.code_mode_executors().placement(session) {
            Placement::Local => json!("this machine"),
            Placement::Hand(hand) => json!({
                "hand": self.hand(&hand, session),
                "note": "Exec cells for this session run on this hand, starting in its directory; use its paths rather than this machine's.",
            }),
        }
    }
    fn hand(&self, hand: &HandRoute, session: &str) -> Value {
        let runner = self.pool.list().into_iter().find(|r| *r.name == *hand.name);
        let tools = hand
            .host
            .as_ref()
            .and_then(|h| h.tool_definitions(session).ok())
            .map(|defs| defs.iter().map(|d| d.name().to_owned()).collect::<Vec<_>>());
        json!({
            "name": &*hand.name,
            "status": runner.as_ref().map_or_else(|| "disconnected".to_owned(), |r| runner_status_str(&r.status)),
            "directory": runner.and_then(|r| r.workspace),
            "tools": tools,
        })
    }
}
fn runner_status_str(s: &RunnerStatus) -> String {
    match s {
        RunnerStatus::Connecting => "connecting".to_owned(),
        RunnerStatus::Ready => "ready".to_owned(),
        RunnerStatus::Disconnected => "disconnected".to_owned(),
        RunnerStatus::Failed(e) => format!("failed: {e}"),
    }
}
fn runner_info_json(info: RunnerInfo) -> Value {
    let mode = match info.mode {
        RemoteMode::Alongside => "alongside",
        RemoteMode::Replace => "replace",
    };
    let mut v = json!({
        "name": info.name,
        "url": info.endpoint,
        "mode": mode,
        "status": runner_status_str(&info.status),
        "tool_count": info.tool_count,
    });
    match info.protocol {
        RunnerProtocol::Tools => {
            v["protocol"] = json!("tools");
            v["mount"] = json!(format!("/{}", info.name));
        }
        RunnerProtocol::CodeMode => {
            v["protocol"] = json!("code_mode");
            v["workspace"] = json!(info.workspace);
        }
    }
    v
}
