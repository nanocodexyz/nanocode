use super::{
    capacity::TurnCapacity,
    message::MAX_MESSAGE_BYTES,
    model::{
        AgentDescriptor, AgentId, AgentStatus, AgentUpdate, MessageId, MessagePriority,
        MessagePurpose, agent_prompt,
    },
    policy::{SpawnParent, SpawnPolicy, SpawnPolicyError, SpawnProvider},
    runtime::{
        AgentDirectoryEntry, AgentSummary, OutputContract, Registry, RegistryFuture,
        SubmissionOutcome, UnstartedState, WaitCall, forward_events,
    },
};
use nanocode_agent_core::usage::{UsdAmount, usd_number};
use nanocode_agent_core::{
    Agent, AgentEvents, AgentHandle, ClaudeModel, ForkRequest, HarnessFamily, Model,
    ModelSelection, ReasoningMode, SpawnOptions, Thinking,
};
use nanocode_sync::{Atom, oneshot};
use nanocode_tool_contracts::{
    Tool, ToolCallFuture, ToolCollection, ToolContext, ToolDefinition, ToolInput, ToolOutput,
    ToolResult,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{Arc, LazyLock, Weak},
    time::Duration,
};

const DEFAULT_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) const SPAWN_AGENT_TOOL: &str = "spawn_agent";
pub(crate) const SUBMIT_RESULT_TOOL: &str = "submit_result";
pub(crate) const SEND_AGENT_MESSAGE_TOOL: &str = "send_agent_message";
const LIST_AGENTS_TOOL: &str = "list_agents";
const LIST_MODELS_TOOL: &str = "list_models";
const LIST_AGENT_MODELS_TOOL: &str = "list_agent_models";
const WAIT_AGENT_TOOL: &str = "wait_agent";

fn answered(result: ToolResult) -> ToolOutput {
    result.unwrap_or_else(|error| ToolOutput::error(error.to_string()))
}

fn live_registry(registry: &Weak<Registry>) -> std::io::Result<Arc<Registry>> {
    registry
        .upgrade()
        .ok_or_else(|| std::io::Error::other("subagent runtime is closed"))
}

fn schema(text: &str) -> Value {
    serde_json::from_str(text).expect("subagent tool schemas are valid JSON")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentTask {
    pub role: String,
    pub task: String,
    pub output_schema: Value,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum OutputContractNode {
    Object { fields: Vec<OutputContractField> },
    Array { items: Box<Self> },
    String,
    StringEnum { values: Vec<String> },
    Integer,
    Number,
    Boolean,
    Null,
    Any,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OutputContractField {
    name: String,
    schema: OutputContractNode,
    required: bool,
}

impl OutputContractNode {
    fn into_schema(self) -> std::io::Result<Value> {
        Ok(match self {
            Self::Object { fields } => {
                let mut dedup = BTreeMap::new();
                for f in fields {
                    if dedup.contains_key(&f.name) {
                        return Err(std::io::Error::other(format!(
                            "duplicate output_contract field name: {}",
                            f.name
                        )));
                    }
                    dedup.insert(f.name, (f.schema, f.required));
                }
                let mut properties = Map::new();
                let mut required = Vec::new();
                for (name, (schema, req)) in dedup {
                    if req {
                        required.push(name.clone());
                    }
                    properties.insert(name, schema.into_schema()?);
                }
                json!({ "type": "object", "properties": properties, "required": required, "additionalProperties": false })
            }
            Self::Array { items } => json!({ "type": "array", "items": items.into_schema()? }),
            Self::String => json!({ "type": "string" }),
            Self::StringEnum { values } => {
                if values.is_empty() {
                    return Err(std::io::Error::other(
                        "output_contract string_enum requires at least one value",
                    ));
                }
                json!({ "type": "string", "enum": values })
            }
            Self::Integer => json!({ "type": "integer" }),
            Self::Number => json!({ "type": "number" }),
            Self::Boolean => json!({ "type": "boolean" }),
            Self::Null => json!({ "type": "null" }),
            Self::Any => Value::Bool(true),
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SpawnAgentTask {
    role: String,
    task: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    harness: Option<HarnessFamily>,
    #[serde(default)]
    thinking: Option<Thinking>,
    #[serde(default)]
    reasoning_mode: Option<ReasoningMode>,
    #[serde(default, with = "usd_number")]
    budget_usd: Option<UsdAmount>,
    #[serde(default)]
    output_schema: Option<Value>,
    #[serde(default)]
    output_contract: Option<OutputContractNode>,
}

impl SpawnAgentTask {
    fn into_parts_with_parent(
        self,
        parent: Option<HarnessFamily>,
        policy: &SpawnPolicy,
    ) -> std::io::Result<(AgentTask, SpawnOptions, Option<UsdAmount>)> {
        let output_schema = match (self.output_contract, self.output_schema) {
            (Some(contract), None) => contract.into_schema()?,
            (None, Some(schema)) => schema,
            (None, None) => json!({ "type": "string" }),
            (Some(_), Some(_)) => {
                return Err(std::io::Error::other(
                    "pass output_contract alone: output_schema is its legacy form, so give one of them, or null output_contract for a plain string result",
                ));
            }
        };
        let mut options = SpawnOptions::new();
        if let Some(mode) = self.reasoning_mode {
            options = options.reasoning_mode(mode);
        }
        if let Some(model) = self.model {
            let providers = policy.providers.as_deref().unwrap_or_default();
            let routed = providers.iter().find_map(|p| {
                let id = model.strip_prefix(p.name.as_str())?.strip_prefix('/')?;
                Some((p, id.to_owned()))
            });
            let (provider, model) = match routed {
                Some((p, id)) => (Some(p), id),
                None => (None, model),
            };
            let backend = match self.harness.clone() {
                Some(harness) => harness,
                None => match provider
                    .and_then(|p| listed_family(p, &model))
                    .or_else(|| offered_family(policy, parent.as_ref(), &model))
                {
                    Some(family) => family,
                    None => inferred_harness(parent, &model)?,
                },
            };
            let sel = ModelSelection::new(backend, model);
            let sel = if let Some(known) = sel.as_codex() {
                ModelSelection::Codex(known)
            } else if let Some(known) = sel.as_claude() {
                ModelSelection::Claude(known)
            } else {
                sel
            };
            if let Some(p) = provider {
                options = options.provider(&p.name);
            }
            options = options.harness_model(sel);
        }
        if let Some(harness) = self.harness {
            options = options.harness(harness);
        }
        if let Some(thinking) = self.thinking {
            options = options.thinking(thinking);
        }
        options.validate_harness().map_err(std::io::Error::other)?;
        Ok((
            AgentTask {
                role: self.role,
                task: self.task,
                output_schema,
            },
            options,
            self.budget_usd,
        ))
    }
}

#[derive(Serialize)]
pub struct AgentStartReport {
    pub agent_id: AgentId,
    pub role: String,
    pub status: AgentStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelSelection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<Thinking>,
    pub reasoning_mode: ReasoningMode,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "usd_number::serialize"
    )]
    pub budget_usd: Option<UsdAmount>,
}

impl AgentStartReport {
    fn running(descriptor: &AgentDescriptor) -> Self {
        Self {
            agent_id: descriptor.id,
            role: descriptor.role.clone(),
            status: AgentStatus::Running,
            model: descriptor.model.clone(),
            thinking: descriptor.thinking,
            reasoning_mode: descriptor.reasoning_mode,
            budget_usd: descriptor.budget_usd,
        }
    }
}

fn listed_family(provider: &SpawnProvider, model: &str) -> Option<HarnessFamily> {
    provider
        .models
        .iter()
        .find(|listed| listed.as_str() == model)
        .map(ModelSelection::family)
}

fn offered_family(
    policy: &SpawnPolicy,
    parent: Option<&HarnessFamily>,
    model: &str,
) -> Option<HarnessFamily> {
    let families: Vec<_> = policy
        .offered_models()?
        .iter()
        .filter(|offered| offered.as_str() == model)
        .map(ModelSelection::family)
        .collect();
    if parent.is_some_and(|p| families.contains(p)) {
        return None;
    }
    match families.as_slice() {
        [family] => Some(family.clone()),
        _ => None,
    }
}

fn inferred_harness(parent: Option<HarnessFamily>, model: &str) -> std::io::Result<HarnessFamily> {
    let parent = parent
        .ok_or_else(|| std::io::Error::other("a model requires a backend selection or parent"))?;
    if Model::known(model).is_some() {
        Ok(HarnessFamily::Codex)
    } else if model.parse::<ClaudeModel>().is_ok() {
        Ok(HarnessFamily::Claude)
    } else if model.to_ascii_lowercase().starts_with("gemini-") {
        Ok(HarnessFamily::new("antigravity"))
    } else {
        Ok(parent)
    }
}

#[inline(never)]
fn spawn_parent<'a>(
    parent: &'a AgentHandle,
    registry: &'a Registry,
    session_id: &'a str,
) -> RegistryFuture<'a, AgentToolResult<SpawnParent>> {
    Box::pin(async move {
        let registered = registry.descriptor_for_session(session_id).await.is_some();
        let (model, thinking) = parent.settings().await?;
        Ok(SpawnParent {
            model,
            registered,
            thinking: Some(thinking),
            reasoning_mode: parent.reasoning_mode().await?,
        })
    })
}

fn admit_options(
    policy: &SpawnPolicy,
    parent: &SpawnParent,
    options: SpawnOptions,
) -> AgentToolResult<SpawnOptions> {
    let thinking = parent
        .thinking
        .ok_or(SpawnPolicyError::ParentThinkingUnknown)?;
    let options = match &policy.default_model {
        Some(default_model)
            if options.selected_harness().is_none()
                && options.selected_harness_model().is_none() =>
        {
            options
                .harness(default_model.family())
                .harness_model(default_model.clone())
        }
        _ => options,
    };
    let options = options.resolve(parent.model.clone(), thinking)?;
    policy.admit(
        parent,
        options.selected_harness_model().as_ref(),
        options.selected_thinking(),
    )?;
    policy.admit_reasoning_mode(
        parent,
        options.selected_reasoning_mode().unwrap_or_default(),
    )?;
    Ok(options)
}

async fn resolve_route(
    router: &Option<Arc<dyn crate::SpawnRouter>>,
    session_id: &str,
    role: &str,
    task: &str,
    options: &SpawnOptions,
    host_context: Option<&str>,
) -> AgentToolResult<Option<crate::SpawnDecision>> {
    let Some(router) = router else {
        return Ok(None);
    };
    let route = router
        .resolve_spawn(session_id, role, task, options.clone(), host_context)
        .await?;
    route.validate(options.clone())?;
    Ok(Some(route))
}

async fn bind_child_route(
    router: &Option<Arc<dyn crate::SpawnRouter>>,
    route: &Option<crate::SpawnDecision>,
    parent_session: &str,
    child: &Agent,
    host_context: Option<&str>,
) -> AgentToolResult<()> {
    if let (Some(router), Some(route)) = (router, route)
        && let Err(error) = router.bind(
            parent_session,
            child.session_id(),
            route.reference(),
            host_context,
        )
    {
        let _ = child.shutdown().await;
        return Err(error.into());
    }
    Ok(())
}

async fn child_settings(
    child: &Agent,
    policy: Option<(&Registry, &SpawnParent)>,
) -> std::io::Result<(Option<ModelSelection>, Option<Thinking>, ReasoningMode)> {
    match child.settings().await {
        Ok((model, thinking, reasoning_mode)) => {
            if let Some((registry, parent)) = policy {
                let policy = registry.spawn_policy();
                policy.admit(parent, Some(&model), Some(thinking))?;
                policy.admit_reasoning_mode(parent, reasoning_mode)?;
            }
            Ok((Some(model), Some(thinking), reasoning_mode))
        }
        Err(error) => match policy {
            Some((registry, _)) if !registry.spawn_policy().is_unrestricted() => {
                Err(SpawnPolicyError::ChildSettingsUnknown {
                    reason: error.to_string(),
                }
                .into())
            }
            _ => Ok((None, None, ReasoningMode::Standard)),
        },
    }
}

async fn child_settings_or_abandon(
    child: &Agent,
    policy: Option<(&Registry, &SpawnParent)>,
) -> AgentToolResult<(Option<ModelSelection>, Option<Thinking>, ReasoningMode)> {
    match child_settings(child, policy).await {
        Ok(settings) => Ok(settings),
        Err(error) => {
            child.abandon_created().await;
            Err(error.into())
        }
    }
}

async fn abandon_all(children: &[(Agent, AgentEvents)]) {
    for (child, _) in children {
        child.abandon_created().await;
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitTask {
    agent_ids: Vec<AgentId>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TargetAgent {
    agent_id: AgentId,
}

const fn default_true() -> bool {
    true
}

fn deserialize_agent_ids<'de, D>(deserializer: D) -> Result<Option<Vec<AgentId>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let ids = Vec::<AgentId>::deserialize(deserializer)?;
    if ids.iter().any(|id| id.get() == 0) {
        return Err(serde::de::Error::custom(
            "each agent_ids entry must be at least 1",
        ));
    }
    Ok(Some(ids))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DirectoryTask {
    #[serde(default, deserialize_with = "deserialize_agent_ids")]
    agent_ids: Option<Vec<AgentId>>,
    #[serde(default = "default_true")]
    include_output: bool,
    #[serde(default)]
    include_completed: bool,
    #[serde(default)]
    include_self: bool,
    #[serde(default)]
    after_agent_id: Option<AgentId>,
    #[serde(default)]
    limit: Option<std::num::NonZeroUsize>,
}

#[derive(Serialize)]
struct AgentDirectory {
    agents: Vec<AgentDirectoryEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_after_agent_id: Option<AgentId>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendMessageTask {
    agent_id: AgentId,
    message: String,
    #[serde(default)]
    priority: MessagePriority,
    #[serde(default)]
    purpose: MessagePurpose,
    #[serde(default)]
    in_reply_to: Option<MessageId>,
}

fn agent_reports(
    agents: Vec<AgentSummary>,
    delivered: &HashSet<AgentId>,
) -> serde_json::Result<Vec<Value>> {
    agents
        .into_iter()
        .map(|agent| {
            let id = agent.agent_id;
            let mut report = serde_json::to_value(AgentSummary {
                task: crate::runtime::bounded_summary(&agent.task),
                ..agent
            })?;
            if delivered.contains(&id)
                && let Some(status) = report.get_mut("status").and_then(Value::as_object_mut)
            {
                status.remove("output");
            }
            Ok(report)
        })
        .collect()
}

fn json_output(value: &impl Serialize) -> ToolResult {
    Ok(ToolOutput::from_json(serde_json::to_value(value)?, true))
}

pub type AgentToolResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync + 'static>>;

pub async fn start_agent(
    parent: &AgentHandle,
    registry: &Arc<Registry>,
    session_id: &str,
    task: AgentTask,
) -> AgentToolResult<AgentStartReport> {
    start_agent_with(parent, registry, session_id, task, SpawnOptions::new()).await
}

pub async fn start_agents(
    parent: &AgentHandle,
    registry: &Arc<Registry>,
    session_id: &str,
    tasks: Vec<AgentTask>,
) -> AgentToolResult<Vec<AgentStartReport>> {
    start_agents_observed(parent, registry, session_id, tasks, |_| {}).await
}

#[doc(hidden)]
pub async fn start_agents_observed(
    parent: &AgentHandle,
    registry: &Arc<Registry>,
    session_id: &str,
    tasks: Vec<AgentTask>,
    observe_session: impl Fn(&str) + Send + Sync + 'static,
) -> AgentToolResult<Vec<AgentStartReport>> {
    registry.register_handle(parent.clone());
    let policy_parent = spawn_parent(parent, registry, session_id).await?;
    let prepared: Vec<_> = tasks
        .into_iter()
        .map(|task| {
            let contract = OutputContract::compile(&task.output_schema)?;
            Ok::<_, std::io::Error>((task, contract))
        })
        .collect::<Result<_, _>>()?;
    let capacities = registry.reserve_turns(prepared.len()).await?;
    registry.admit_spawn(session_id).await?;
    let mut startup = registry.batch_startup();
    let reservations = registry.reserve_many(session_id, prepared.len()).await?;
    let host_context = registry.host_context_for_session(session_id).await;
    let ledger = registry.facts_spawns(session_id).await?;
    let sessions: Vec<Option<String>> = (0..prepared.len() as u64)
        .map(|index| {
            ledger
                .as_ref()
                .filter(|_| !crate::sim::mutated(crate::sim::Mutation::FactsSpawnIdsRandom))
                .map(|ledger| ledger.state(session_id, index))
        })
        .collect();
    let mut used = Vec::with_capacity(prepared.len());
    let router = registry.spawn_router();
    let children = if router.is_none()
        && registry.spawn_policy().default_model.is_none()
        && ledger.is_none()
    {
        admit_options(
            &registry.spawn_policy(),
            &policy_parent,
            SpawnOptions::new(),
        )?;
        parent
            .spawn_many_observed_with_host_context(
                prepared.len(),
                observe_session,
                host_context.clone(),
            )
            .await?
    } else {
        let mut plan = Vec::with_capacity(prepared.len());
        if let Some(router) = &router {
            for (task, _) in &prepared {
                let route = router
                    .resolve_spawn(
                        session_id,
                        &task.role,
                        &task.task,
                        SpawnOptions::new(),
                        host_context.as_deref(),
                    )
                    .await?;
                route.validate(SpawnOptions::new())?;
                let opts = admit_options(
                    &registry.spawn_policy(),
                    &policy_parent,
                    route.options(SpawnOptions::new()),
                )?;
                plan.push((Some(route), opts));
            }
        } else {
            let opts = admit_options(
                &registry.spawn_policy(),
                &policy_parent,
                SpawnOptions::new(),
            )?;
            for _ in 0..prepared.len() {
                plan.push((None, opts.clone()));
            }
        }
        let mut children = Vec::with_capacity(plan.len());
        for (index, (route, opts)) in plan.into_iter().enumerate() {
            let opts = match if route.is_some() {
                admit_options(&registry.spawn_policy(), &policy_parent, opts)
            } else {
                Ok(opts)
            } {
                Ok(opts) => sessioned(opts, &sessions, index),
                Err(error) => {
                    abandon_all(&children).await;
                    return Err(error);
                }
            };
            used.push(opts.clone());
            let child = match parent
                .spawn_with_host_context(opts, host_context.clone())
                .await
            {
                Ok(child) => child,
                Err(error) => {
                    abandon_all(&children).await;
                    return Err(error.into());
                }
            };
            observe_session(child.0.session_id());
            if let (Some(router), Some(route)) = (&router, &route)
                && let Err(error) = router.bind(
                    session_id,
                    child.0.session_id(),
                    route.reference(),
                    host_context.as_deref(),
                )
            {
                child.0.abandon_created().await;
                abandon_all(&children).await;
                return Err(error.into());
            }
            children.push(child);
        }
        children
    };

    let mut settings = Vec::with_capacity(children.len());
    for (child, _) in &children {
        match child_settings(child, Some((registry, &policy_parent))).await {
            Ok(value) => settings.push(value),
            Err(error) => {
                abandon_all(&children).await;
                return Err(error.into());
            }
        }
    }

    if let Some(ledger) = &ledger {
        let ids: Vec<AgentId> = reservations.iter().map(|r| r.id).collect();
        if let Err(error) = record_batch(ledger, &ids, &prepared, &used, &children, &sessions).await
        {
            abandon_all(&children).await;
            return Err(error);
        }
    }
    let mut reports = Vec::with_capacity(prepared.len());
    let mut launches = Vec::with_capacity(prepared.len());
    let mut additions = Vec::with_capacity(prepared.len());
    for (
        index,
        ((((res, (task, contract)), (child, events)), capacity), (model, thinking, mode)),
    ) in reservations
        .into_iter()
        .zip(prepared)
        .zip(children)
        .zip(capacities)
        .zip(settings)
        .enumerate()
    {
        let id = res.id;
        let descriptor = AgentDescriptor {
            id,
            session_id: child.session_id().to_string(),
            role: task.role,
            task: task.task.clone(),
            parent: res.parent,
            model,
            thinking,
            reasoning_mode: mode,
            budget_usd: None,
        };
        let (start_events, events_ready) = oneshot::channel();
        let event_task = forward_events(
            res.root_session_id.clone(),
            id,
            res.parent,
            events,
            events_ready,
            Arc::downgrade(registry),
            registry.updates.clone(),
        );
        let spawned = ledger.as_ref().map(|l| super::durable::Spawned {
            session: session_id.to_owned(),
            call: l.call(index as u64),
        });
        let marks = match registry
            .insert(
                res.root_session_id.clone(),
                descriptor.clone(),
                host_context.clone(),
                child,
                event_task,
                contract,
                spawned,
            )
            .await
        {
            Ok(marks) => marks,
            Err(error) => return Err(startup.fail(error).await.into()),
        };
        startup.track(&res.root_session_id, id);
        reports.push(AgentStartReport::running(&descriptor));
        additions.push((res.root_session_id.clone(), descriptor, start_events, marks));
        launches.push((
            res.root_session_id,
            id,
            agent_prompt(id, &task.task, None),
            capacity,
        ));
    }

    for (root, descriptor, start_events, marks) in additions {
        registry.send(&root, AgentUpdate::Added(descriptor));
        let _ = start_events.send((0, marks));
    }

    let launches = launches
        .into_iter()
        .map(|(root, id, prompt, capacity)| async move {
            registry
                .launch_initial_turn(&root, id, prompt, capacity)
                .await
        });
    if let Some(error) = nanocode_sync::join_in_order(launches)
        .await
        .into_iter()
        .find_map(Result::err)
    {
        return Err(startup.fail(error).await.into());
    }
    startup.commit().await?;
    Ok(reports)
}

fn sessioned(options: SpawnOptions, sessions: &[Option<String>], index: usize) -> SpawnOptions {
    match sessions.get(index).cloned().flatten() {
        Some(session) => options.session_id(session),
        None => options,
    }
}

fn opened_as(child: &Agent, session: Option<&String>) -> AgentToolResult<()> {
    match session {
        Some(session) if child.session_id() != session => Err(format!(
            "internal error, not retryable: the child opened session {} instead of {session};              spawning again fails the same way",
            child.session_id()
        )
        .into()),
        _ => Ok(()),
    }
}

async fn record_batch(
    ledger: &crate::facts::Ledger,
    ids: &[AgentId],
    prepared: &[(AgentTask, OutputContract)],
    used: &[SpawnOptions],
    children: &[(Agent, AgentEvents)],
    sessions: &[Option<String>],
) -> AgentToolResult<()> {
    assert_eq!(
        ids.len(),
        prepared.len(),
        "a batch reserves one id per task"
    );
    assert_eq!(
        used.len(),
        prepared.len(),
        "a facts-only batch spawns each child alone"
    );
    for ((child, _), session) in children.iter().zip(sessions) {
        opened_as(child, session.as_ref())?;
    }
    if crate::sim::mutated(crate::sim::Mutation::FactsBatchSpawnUnlogged) {
        return Ok(());
    }
    let spawns: Vec<_> = ids
        .iter()
        .zip(prepared)
        .zip(used)
        .enumerate()
        .map(|(index, ((id, (task, _)), options))| crate::facts::Spawn {
            call: ledger.call(index as u64),
            agent_id: *id,
            role: task.role.clone(),
            task: task.task.clone(),
            output_schema: task.output_schema.clone(),
            fork: false,
            budget_usd: None,
            options: super::durable::Unstarted::of(options),
            nested: None,
        })
        .collect();
    ledger
        .record(&spawns)
        .await
        .map_err(std::io::Error::other)?;
    Ok(())
}

#[derive(Default)]
struct StartArgs<'a> {
    options: SpawnOptions,
    budget: Option<UsdAmount>,
    host_context: Option<Arc<str>>,
    fork: bool,
    capacity: Option<TurnCapacity>,
    called: Option<Called<'a>>,
}

pub async fn start_agent_with(
    parent: &AgentHandle,
    registry: &Arc<Registry>,
    session_id: &str,
    task: AgentTask,
    options: SpawnOptions,
) -> AgentToolResult<AgentStartReport> {
    let host_context = registry.host_context_for_session(session_id).await;
    start_child(
        parent,
        registry,
        session_id,
        task,
        StartArgs {
            options,
            host_context,
            ..Default::default()
        },
    )
    .await
}

#[doc(hidden)]
pub async fn start_agent_called(
    parent: &AgentHandle,
    registry: &Arc<Registry>,
    session_id: &str,
    task: AgentTask,
    call_id: &str,
) -> AgentToolResult<AgentStartReport> {
    let host_context = registry.host_context_for_session(session_id).await;
    start_child(
        parent,
        registry,
        session_id,
        task,
        StartArgs {
            host_context,
            called: Some(Called::Direct(call_id)),
            ..Default::default()
        },
    )
    .await
}

pub async fn start_fork_agent(
    parent: &AgentHandle,
    registry: &Arc<Registry>,
    session_id: &str,
    task: AgentTask,
) -> AgentToolResult<AgentStartReport> {
    let host_context = registry.host_context_for_session(session_id).await;
    start_child(
        parent,
        registry,
        session_id,
        task,
        StartArgs {
            host_context,
            fork: true,
            ..Default::default()
        },
    )
    .await
}

#[doc(hidden)]
pub async fn reopen_facts(
    parent: &AgentHandle,
    registry: &Arc<Registry>,
    root_session_id: &str,
) -> AgentToolResult<crate::facts::Tree> {
    reopened_facts(parent, registry, root_session_id, Reopen::All, &|| {}).await
}

#[doc(hidden)]
pub async fn list_facts(
    parent: &AgentHandle,
    registry: &Arc<Registry>,
    root_session_id: &str,
) -> AgentToolResult<crate::facts::Tree> {
    let mode = if crate::sim::mutated(crate::sim::Mutation::FactsListingResumes) {
        Reopen::All
    } else {
        Reopen::List
    };
    reopened_facts(parent, registry, root_session_id, mode, &|| {}).await
}

pub(crate) enum Reopen<'a> {
    List,
    All,
    Moved(&'a BTreeMap<AgentId, String>),
}

pub(crate) async fn reopened_facts(
    parent: &AgentHandle,
    registry: &Arc<Registry>,
    root_session_id: &str,
    mode: Reopen<'_>,
    listed: &(dyn Fn() + Send + Sync),
) -> AgentToolResult<crate::facts::Tree> {
    registry.register_handle(parent.clone());
    let host = registry
        .facts_host(root_session_id)
        .ok_or("a facts-only root reopens only with its facts host kept")?;
    let resume = !matches!(mode, Reopen::List);
    let moved = match mode {
        Reopen::Moved(moved) => Some(moved),
        Reopen::List | Reopen::All => None,
    };
    let (mut tree, mut usage) = crate::facts::rebuild_for(
        &*host.logs,
        &*host.calls,
        host.probe.as_deref(),
        root_session_id,
        registry.remote_reruns(),
        moved,
    )
    .await?;
    let mut reattached = BTreeSet::new();
    for child in &mut tree.children {
        if !child.started || !child.cut || child.submitted.is_some() {
            continue;
        }
        let request_id = child
            .open
            .as_ref()
            .map(|(turn, _)| turn.clone())
            .unwrap_or_else(|| crate::harness::Delivery::Task.request_id(&child.state));
        if registry
            .can_reattach_remote(&child.state, &request_id)
            .await
        {
            child.cut = false;
            child.assign = false;
            reattached.insert(child.state.clone());
        }
    }
    registry.facts_reopened(root_session_id, &tree);
    registry
        .facts_messages(root_session_id, tree.messages)
        .await;
    registry.load_providers().await;
    let policy = registry.spawn_policy();
    let host_context = registry.host_context_for_session(root_session_id).await;
    let mut families = BTreeMap::from([(root_session_id.to_owned(), parent.harness_family())]);
    for child in &tree.children {
        if !child.acknowledged && !child.started {
            continue;
        }
        let parent_family = families
            .get(&child.of.parent)
            .cloned()
            .unwrap_or_else(|| parent.harness_family());
        let (task, options, budget) = match child.origin {
            crate::facts::Origin::Call => {
                serde_json::from_slice::<SpawnAgentTask>(&child.input)?
                    .into_parts_with_parent(Some(parent_family.clone()), &policy)?
            }
            crate::facts::Origin::Spawned { .. } => {
                let spawn: crate::facts::Spawn = serde_json::from_slice(&child.input)?;
                let options = spawn.options.options(&child.state);
                let task = AgentTask {
                    role: spawn.role,
                    task: spawn.task,
                    output_schema: spawn.output_schema,
                };
                (task, options, spawn.budget_usd)
            }
        };
        let parent_id = if child.of.parent == root_session_id {
            None
        } else {
            Some(
                registry
                    .agent_for_session(root_session_id, &child.of.parent)
                    .await
                    .ok_or("a reopened child names a parent the task tree does not hold")?,
            )
        };
        let contract = OutputContract::compile(&task.output_schema)?;
        let child_family = options
            .selected_harness_model()
            .map(|m| m.family())
            .or_else(|| options.selected_harness())
            .unwrap_or(parent_family);
        families.insert(child.state.clone(), child_family);
        let descriptor = AgentDescriptor {
            id: child.of.agent_id,
            session_id: child.state.clone(),
            role: task.role,
            task: task.task,
            parent: parent_id,
            model: options.selected_harness_model(),
            thinking: options.selected_thinking(),
            reasoning_mode: options.selected_reasoning_mode().unwrap_or_default(),
            budget_usd: budget,
        };
        let mut unstarted = super::durable::Unstarted::of(&options);
        unstarted.assign = child.started && child.assign;
        unstarted.reopened = child.started
            && (child.open.is_none() || child.cut)
            && !reattached.contains(&child.state)
            && !crate::sim::mutated(crate::sim::Mutation::FactsReopenRestarts);
        let cut = unstarted.reopened && child.cut && child.submitted.is_none();
        let settled = unstarted.reopened && !cut;
        registry
            .insert_unstarted(
                root_session_id.to_owned(),
                descriptor.clone(),
                host_context.clone(),
                contract,
                Some(super::durable::Spawned {
                    session: child.of.parent.clone(),
                    call: child
                        .nested
                        .clone()
                        .unwrap_or_else(|| child.of.call.clone()),
                }),
                UnstartedState {
                    runtime: unstarted,
                    start: resume,
                    usage: usage.remove(&child.state).unwrap_or_default(),
                },
            )
            .await?;
        registry.send(root_session_id, AgentUpdate::Added(descriptor));
        if child.origin == (crate::facts::Origin::Spawned { fork: true }) && !child.started {
            registry
                .fail_unstarted(
                    root_session_id,
                    child.of.agent_id,
                    format!(
                        "subagent {} was forked, but its first turn was never recorded, so the history it inherited is lost; fork it again",
                        child.of.agent_id
                    ),
                    resume,
                )
                .await;
            continue;
        }
        if resume {
            let capacity = registry.reserve_turn().await?;
            start_unstarted(registry, root_session_id, child.of.agent_id, capacity).await;
        }
        if cut {
            registry
                .facts_cut(root_session_id, child.of.agent_id, resume)
                .await;
        }
        if settled {
            registry
                .facts_settled(
                    root_session_id,
                    child.of.agent_id,
                    child.output.clone(),
                    child.submitted,
                    child.finished,
                    child.settled.clone(),
                )
                .await;
        }
    }
    let mut sends: Vec<_> = tree.sends.iter().filter(|sent| sent.acknowledged).collect();
    sends.sort_by(|l, r| {
        l.id.is_none()
            .cmp(&r.id.is_none())
            .then_with(|| l.id.cmp(&r.id))
            .then_with(|| l.parent.cmp(&r.parent))
            .then_with(|| l.call.cmp(&r.call))
    });
    for sent in sends {
        if tree.is_delivered(&sent.parent, &sent.call) {
            if let Some(id) = sent.id
                && let Ok(msg) = serde_json::from_slice::<SendMessageTask>(&sent.input)
            {
                registry
                    .restore_fact_message(
                        &sent.parent,
                        id,
                        sent.thread_id,
                        msg.agent_id,
                        msg.priority,
                        msg.purpose,
                        msg.in_reply_to,
                        msg.message,
                    )
                    .await;
            }
            continue;
        }
        if !resume || crate::sim::mutated(crate::sim::Mutation::FactsReopenForgetsSends) {
            continue;
        }
        let msg: SendMessageTask = serde_json::from_slice(&sent.input)?;
        registry
            .resend_message(
                &sent.parent,
                &sent.call,
                sent.id.filter(|_| {
                    !crate::sim::mutated(crate::sim::Mutation::FactsRedeliveryRenumbered)
                }),
                msg.agent_id,
                msg.priority,
                msg.purpose,
                msg.in_reply_to,
                msg.message,
            )
            .await?;
    }
    listed();
    Ok(tree)
}

#[derive(Clone, Copy)]
enum Called<'a> {
    Direct(&'a str),
    Nested(&'a str),
}

impl<'a> Called<'a> {
    const fn id(self) -> &'a str {
        match self {
            Self::Direct(id) | Self::Nested(id) => id,
        }
    }
}

async fn prepare_spawn(
    parent: &AgentHandle,
    registry: &Arc<Registry>,
    session_id: &str,
    options: &SpawnOptions,
    budget: Option<UsdAmount>,
    fork: bool,
) -> AgentToolResult<SpawnParent> {
    if let Some(budget) = budget {
        admit_budget(registry, session_id, budget).await?;
    }
    registry.register_handle(parent.clone());
    let policy_parent = spawn_parent(parent, registry, session_id).await?;
    if !fork {
        registry.spawn_policy().admit_reasoning_mode(
            &policy_parent,
            options.selected_reasoning_mode().unwrap_or_default(),
        )?;
    }
    Ok(policy_parent)
}

#[inline(never)]
fn start_child<'a>(
    parent: &'a AgentHandle,
    registry: &'a Arc<Registry>,
    session_id: &'a str,
    task: AgentTask,
    args: StartArgs<'a>,
) -> RegistryFuture<'a, AgentToolResult<AgentStartReport>> {
    Box::pin(async move {
        let StartArgs {
            options,
            budget,
            host_context,
            fork,
            capacity,
            called,
        } = args;
        if fork && parent.session_id() != session_id {
            return Err("child caller identity must match its native parent handle".into());
        }
        let policy_parent =
            prepare_spawn(parent, registry, session_id, &options, budget, fork).await?;
        let AgentTask {
            role,
            task,
            output_schema,
        } = task;
        let contract = OutputContract::compile(&output_schema)?;
        let capacity = match capacity {
            Some(capacity) => capacity,
            None => registry.reserve_turn().await?,
        };
        registry.admit_spawn(session_id).await?;
        let mut startup = registry.batch_startup();
        let res = registry.reserve(session_id).await?;
        let id = res.id;
        let host_context = match host_context {
            Some(ctx) => Some(ctx),
            None => registry.host_context_for_session(session_id).await,
        };
        let router = (!fork).then(|| registry.spawn_router()).flatten();
        let route = resolve_route(
            &router,
            session_id,
            &role,
            &task,
            &options,
            host_context.as_deref(),
        )
        .await?;
        let options = if fork {
            options
        } else {
            admit_options(
                &registry.spawn_policy(),
                &policy_parent,
                route
                    .as_ref()
                    .map_or_else(|| options.clone(), |r| r.options(options.clone())),
            )?
        };
        let call_id = called.map(Called::id);
        let nested = match called {
            Some(Called::Nested(call)) => Some(call),
            _ => None,
        };
        let ledger = match called {
            None | Some(Called::Nested(_)) => registry.facts_spawns(session_id).await?,
            Some(Called::Direct(_)) => None,
        };
        let session = match (&ledger, call_id) {
            (Some(_), _) if crate::sim::mutated(crate::sim::Mutation::FactsSpawnIdsRandom) => None,
            (Some(ledger), _) => Some(ledger.state(session_id, 0)),
            (None, call) if !fork => registry.facts_child(session_id, call),
            (None, _) => None,
        };
        let options = match &session {
            Some(session) if !fork => options.session_id(session),
            _ => options,
        };
        let (child, events) = if fork {
            let req = match &session {
                Some(session) => ForkRequest::latest().session_id(session.clone()),
                None => ForkRequest::latest(),
            };
            parent.fork(req).await?
        } else {
            parent
                .spawn_with_host_context(options.clone(), host_context.clone())
                .await?
        };
        if ledger.is_some()
            && let Err(error) = opened_as(&child, session.as_ref())
        {
            child.abandon_created().await;
            return Err(error);
        }
        let (model, thinking, reasoning_mode) = child_settings_or_abandon(
            &child,
            (!fork).then_some((registry.as_ref(), &policy_parent)),
        )
        .await?;
        bind_child_route(&router, &route, session_id, &child, host_context.as_deref()).await?;
        let spawned = match (&ledger, call_id) {
            (Some(ledger), _) => {
                let spawn = crate::facts::Spawn {
                    call: ledger.call(0),
                    agent_id: id,
                    role: role.clone(),
                    task: task.clone(),
                    output_schema,
                    fork,
                    budget_usd: budget,
                    options: super::durable::Unstarted::of(&options),
                    nested: nested.map(str::to_owned),
                };
                if let Err(error) = record_one(ledger, spawn).await {
                    child.abandon_created().await;
                    return Err(error);
                }
                Some(super::durable::Spawned {
                    session: session_id.to_owned(),
                    call: nested.map_or_else(|| ledger.call(0), str::to_owned),
                })
            }
            (None, Some(call)) => Some(super::durable::Spawned {
                session: session_id.to_owned(),
                call: call.to_owned(),
            }),
            (None, None) => None,
        };
        let child_session = child.session_id().to_string();
        let descriptor = AgentDescriptor {
            id,
            session_id: child_session.clone(),
            role,
            task: task.clone(),
            parent: res.parent,
            model,
            thinking,
            reasoning_mode,
            budget_usd: budget,
        };
        let report = AgentStartReport::running(&descriptor);
        let (start_events, events_ready) = oneshot::channel();
        let event_task = forward_events(
            res.root_session_id.clone(),
            id,
            res.parent,
            events,
            events_ready,
            Arc::downgrade(registry),
            registry.updates.clone(),
        );
        let marks = registry
            .insert(
                res.root_session_id.clone(),
                descriptor.clone(),
                host_context,
                child,
                event_task,
                contract,
                spawned,
            )
            .await?;
        startup.track(&res.root_session_id, id);
        registry.send(&res.root_session_id, AgentUpdate::Added(descriptor));
        let _ = start_events.send((0, marks));
        let brief = match registry.briefed(&child_session, &task).await {
            Ok(brief) => brief,
            Err(error) => return Err(startup.fail(error).await.into()),
        };
        if let Err(error) = registry
            .launch_initial_turn(
                &res.root_session_id,
                id,
                agent_prompt(id, &brief, budget),
                capacity,
            )
            .await
        {
            return Err(startup.fail(error).await.into());
        }
        startup.commit().await?;
        Ok(report)
    })
}

async fn record_one(
    ledger: &crate::facts::Ledger,
    spawn: crate::facts::Spawn,
) -> AgentToolResult<()> {
    let unlogged = if spawn.fork {
        crate::sim::Mutation::FactsForkSpawnUnlogged
    } else {
        crate::sim::Mutation::FactsBatchSpawnUnlogged
    };
    if !crate::sim::mutated(unlogged) {
        ledger
            .record(&[spawn])
            .await
            .map_err(std::io::Error::other)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn enqueue_child(
    parent: &AgentHandle,
    registry: &Arc<Registry>,
    session_id: &str,
    task: AgentTask,
    options: SpawnOptions,
    budget: Option<UsdAmount>,
    host_context: Option<Arc<str>>,
    call_id: &str,
    nested: bool,
) -> AgentToolResult<AgentStartReport> {
    let policy_parent =
        prepare_spawn(parent, registry, session_id, &options, budget, false).await?;
    let AgentTask {
        role,
        task,
        output_schema,
    } = task;
    let contract = OutputContract::compile(&output_schema)?;
    let admitted = match registry.spawn_router() {
        Some(_) => options.clone(),
        None => admit_options(&registry.spawn_policy(), &policy_parent, options.clone())?,
    };
    registry.admit_spawn(session_id).await?;
    let ledger = if nested && !crate::sim::mutated(crate::sim::Mutation::FactsQueuedSpawnUnlogged) {
        registry.facts_spawns(session_id).await?
    } else {
        None
    };
    let res = registry.reserve(session_id).await?;
    let id = res.id;
    let host_context = match host_context {
        Some(ctx) => Some(ctx),
        None => registry.host_context_for_session(session_id).await,
    };
    if let Some(ledger) = &ledger {
        record_one(
            ledger,
            crate::facts::Spawn {
                call: ledger.call(0),
                agent_id: id,
                role: role.clone(),
                task: task.clone(),
                output_schema: output_schema.clone(),
                fork: false,
                budget_usd: budget,
                options: super::durable::Unstarted::of(&options),
                nested: Some(call_id.to_owned()),
            },
        )
        .await?;
    }
    let descriptor = AgentDescriptor {
        id,
        session_id: match &ledger {
            Some(ledger) => ledger.state(session_id, 0),
            None => registry
                .facts_child(session_id, Some(call_id))
                .unwrap_or_else(|| nanocode_platform::uuid_v7().to_string()),
        },
        role,
        task,
        parent: res.parent,
        model: admitted.selected_harness_model(),
        thinking: admitted.selected_thinking(),
        reasoning_mode: admitted.selected_reasoning_mode().unwrap_or_default(),
        budget_usd: budget,
    };
    let report = AgentStartReport::running(&descriptor);
    registry
        .insert_unstarted(
            res.root_session_id.clone(),
            descriptor.clone(),
            host_context,
            contract,
            Some(super::durable::Spawned {
                session: session_id.to_owned(),
                call: call_id.to_owned(),
            }),
            UnstartedState {
                runtime: super::durable::Unstarted::of(&options),
                start: true,
                usage: Default::default(),
            },
        )
        .await?;
    registry.send(&res.root_session_id, AgentUpdate::Added(descriptor));
    Ok(report)
}

#[inline(never)]
pub(super) fn start_unstarted<'a>(
    registry: &'a Arc<Registry>,
    root_session_id: &'a str,
    id: AgentId,
    capacity: TurnCapacity,
) -> RegistryFuture<'a, ()> {
    Box::pin(async move {
        if let Err(error) = build_unstarted(registry, root_session_id, id, capacity).await {
            registry
                .fail_unstarted(
                    root_session_id,
                    id,
                    format!("subagent {id} could not start: {error}"),
                    true,
                )
                .await;
        }
    })
}

#[inline(never)]
fn build_unstarted<'a>(
    registry: &'a Arc<Registry>,
    root_session_id: &'a str,
    id: AgentId,
    capacity: TurnCapacity,
) -> RegistryFuture<'a, AgentToolResult<()>> {
    Box::pin(async move {
        let _warm = registry.warm(root_session_id, vec![id]).await?;
        let Some(child) = registry.unstarted(root_session_id, id).await else {
            return Ok(());
        };
        if let Some(parent) = child.descriptor.parent {
            registry.ensure_resident(root_session_id, parent).await?;
        }
        let parent = registry
            .session_handle(&child.parent_session)
            .ok_or("the runtime of the agent that spawned it is unavailable")?;
        let policy_parent = spawn_parent(&parent, registry, &child.parent_session).await?;
        let options = child.unstarted.options(&child.descriptor.session_id);
        let router = registry.spawn_router();
        let route = resolve_route(
            &router,
            &child.parent_session,
            &child.descriptor.role,
            &child.descriptor.task,
            &options,
            child.host_context.as_deref(),
        )
        .await?;
        let options = admit_options(
            &registry.spawn_policy(),
            &policy_parent,
            route
                .as_ref()
                .map_or_else(|| options.clone(), |r| r.options(options.clone())),
        )?
        .session_id(&child.descriptor.session_id);
        let schema = OutputContract::compile(&child.output_schema)?.into_schema();
        let respawned = if child.unstarted.restored {
            parent
                .respawn_with_host_context(options.clone(), child.host_context.clone())
                .await
        } else {
            None
        };
        let (agent, events) = match respawned {
            Some(respawned) => respawned?,
            None if child.unstarted.restored => {
                let issued = registry.reissue_unstarted(root_session_id, id).await?;
                parent
                    .spawn_with_host_context(
                        options.session_id(&issued),
                        child.host_context.clone(),
                    )
                    .await?
            }
            None => {
                parent
                    .spawn_with_host_context(options, child.host_context.clone())
                    .await?
            }
        };
        let (model, thinking, reasoning_mode) =
            child_settings_or_abandon(&agent, Some((registry.as_ref(), &policy_parent))).await?;
        bind_child_route(
            &router,
            &route,
            &child.parent_session,
            &agent,
            child.host_context.as_deref(),
        )
        .await?;
        registry
            .attach_started(
                root_session_id,
                id,
                agent,
                events,
                model,
                thinking,
                reasoning_mode,
                schema,
            )
            .await?;
        if child.unstarted.reopened {
            return Ok(());
        }
        let brief = registry
            .briefed(&child.descriptor.session_id, &child.descriptor.task)
            .await?;
        registry
            .launch_initial_turn(
                root_session_id,
                id,
                agent_prompt(id, &brief, child.descriptor.budget_usd),
                capacity,
            )
            .await?;
        Ok(())
    })
}

async fn admit_budget(
    registry: &Registry,
    session_id: &str,
    budget: UsdAmount,
) -> AgentToolResult<()> {
    if !registry.spawn_policy().budgets {
        return Err(
            "budget_usd is not offered here: this host does not meter what subagents spend".into(),
        );
    }
    if budget.nano_usd() == 0 {
        return Err("budget_usd must be more than 0".into());
    }
    if let Some((owner, limit)) = registry
        .budgets(session_id)
        .await
        .into_iter()
        .min_by_key(|(_, limit)| limit.nano_usd())
        && budget.nano_usd() > limit.nano_usd()
    {
        return Err(format!(
            "budget_usd {budget} exceeds the {limit} that agent {owner} and its subagents may spend together"
        )
        .into());
    }
    Ok(())
}

struct SpawnAgent {
    parent: AgentHandle,
    registry: Weak<Registry>,
    code_mode: bool,
}

impl Tool for SpawnAgent {
    fn definition(&self) -> ToolDefinition {
        static LATEST: LazyLock<Atom<Option<Offered>>> = LazyLock::new(Atom::default);
        let Some(registry) = self.registry.upgrade() else {
            return spawn_agent_definition(SpawnPolicy::default(), self.code_mode);
        };
        let cached = registry.spawn_policy.read(|policy| {
            LATEST.read(|latest| {
                latest
                    .as_ref()
                    .filter(|l| {
                        std::ptr::eq(Arc::as_ptr(&l.policy), policy)
                            && l.code_mode == self.code_mode
                    })
                    .map(|l| l.definition.clone())
            })
        });
        if let Some(definition) = cached {
            return definition;
        }
        let policy = registry.spawn_policy.get();
        let definition = spawn_agent_definition(SpawnPolicy::clone(&policy), self.code_mode);
        LATEST.set(Some(Offered {
            policy,
            code_mode: self.code_mode,
            definition: definition.clone(),
        }));
        definition
    }

    fn execute<'a, 'b, 'c>(
        &'a self,
        input: ToolInput,
        context: ToolContext<'b>,
    ) -> ToolCallFuture<'c, ToolResult>
    where
        'a: 'c,
        'b: 'c,
        Self: 'c,
    {
        Box::pin(self.spawn(input, context, false))
    }

    fn recover<'a, 'b, 'c>(
        &'a self,
        input: ToolInput,
        context: ToolContext<'b>,
    ) -> Option<ToolCallFuture<'c, Option<ToolOutput>>>
    where
        'a: 'c,
        'b: 'c,
        Self: 'c,
    {
        Some(Box::pin(async move {
            Some(answered(self.spawn(input, context, true).await))
        }))
    }
}

struct Offered {
    policy: Arc<SpawnPolicy>,
    code_mode: bool,
    definition: ToolDefinition,
}

fn spawn_agent_definition(mut policy: SpawnPolicy, code_mode: bool) -> ToolDefinition {
    static DEFINITIONS: LazyLock<Atom<HashMap<String, ToolDefinition>>> =
        LazyLock::new(Atom::default);
    for provider in policy.providers.iter_mut().flatten() {
        provider.models.clear();
        provider.note = None;
    }
    let key = format!("{policy:?} {code_mode}");
    if let Some(definition) = DEFINITIONS.read(|d| d.get(&key).cloned()) {
        return definition;
    }
    let middle = if code_mode {
        "When Code Mode is available, build multi-agent pipelines in it: start independent subtasks in parallel, await and reduce their results, then dispatch dependent stages. "
    } else {
        "Start independent subtasks in parallel, wait for and reduce their results, then dispatch dependent stages. "
    };
    let tail = if policy.providers.is_some() {
        " A model a provider serves runs as <provider>/<model>, paid as that provider charges (list_models lists them), so a question about models or providers can be answered by spawning a subagent on each."
    } else {
        ""
    };
    let description = format!(
        "Starts a reusable clean-room subagent without inherited conversation history and immediately returns its ID. When the root agent is durable, the task tree survives runtime restarts with the same IDs and interrupted children resume from their latest committed checkpoint; otherwise children are dropped when the parent runtime restarts. Delegate meaningful, separable work and handle trivial or tightly coupled work directly. {middle}Do not repeat delegated work; double-check results against the relevant evidence before relying on them. Use output contracts that expose the fields downstream stages need, keep concurrent write scopes disjoint, and own final synthesis and verification.{tail}"
    );
    let definition = ToolDefinition::function(
        SPAWN_AGENT_TOOL,
        description,
        spawn_agent_parameters_for(&policy),
    )
    .with_strict_parameters()
    .with_output_schema(nanocode_tool_contracts::lazy_json_schema!(
        spawn_agent_output_schema()
    ));
    DEFINITIONS.update(|d| {
        d.insert(key.clone(), definition.clone());
    });
    definition
}

impl SpawnAgent {
    async fn spawn(&self, input: ToolInput, context: ToolContext<'_>, resumed: bool) -> ToolResult {
        let registry = live_registry(&self.registry)?;
        if resumed
            && let Some(descriptor) = registry
                .respawned(context.session_id(), context.call_id())
                .await?
        {
            registry
                .spawned_in_turn(context.session_id(), descriptor.id)
                .await;
            return json_output(&AgentStartReport::running(&descriptor));
        }
        registry.load_providers().await;
        let policy = registry.spawn_policy();
        let (task, options, budget) = input
            .decode_json::<SpawnAgentTask>()?
            .into_parts_with_parent(Some(self.parent.harness_family()), &policy)?;
        let host_context = context.host_context().map(Arc::<str>::from);
        let report = if registry.queues_spawns() {
            enqueue_child(
                &self.parent,
                &registry,
                context.session_id(),
                task,
                options,
                budget,
                host_context,
                context.call_id(),
                context.deferred_output(),
            )
            .await?
        } else {
            let capacity = registry.reserve_turn().await?;
            let parent = self.parent.clone();
            let reg = Arc::clone(&registry);
            let session_id = context.session_id().to_owned();
            let call_id = context.call_id().to_owned();
            let nested = context.deferred_output();
            let pending = super::platform::spawn(async move {
                let called = if nested {
                    Called::Nested(&call_id)
                } else {
                    Called::Direct(&call_id)
                };
                start_child(
                    &parent,
                    &reg,
                    &session_id,
                    task,
                    StartArgs {
                        options,
                        budget,
                        host_context,
                        fork: false,
                        capacity: Some(capacity),
                        called: Some(called),
                    },
                )
                .await
            });
            let _cancel = pending.abort_on_drop();
            pending
                .await
                .map_err(|_| std::io::Error::other("subagent startup was cancelled"))??
        };
        registry
            .spawned_in_turn(context.session_id(), report.agent_id)
            .await;
        json_output(&report)
    }
}

fn memoized(key: &'static str, build: impl FnOnce() -> ToolDefinition) -> ToolDefinition {
    static DEFINITIONS: LazyLock<Atom<HashMap<&'static str, ToolDefinition>>> =
        LazyLock::new(Atom::default);
    if let Some(definition) = DEFINITIONS.read(|d| d.get(key).cloned()) {
        return definition;
    }
    let definition = build();
    DEFINITIONS.update(|d| {
        d.insert(key, definition.clone());
    });
    definition
}

fn unique_nullable(items: impl IntoIterator<Item = Value>) -> Value {
    let mut out = Vec::new();
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out.push(Value::Null);
    Value::Array(out)
}

fn spawn_agent_parameters_for(policy: &SpawnPolicy) -> Value {
    static PARAMETERS: LazyLock<Value> = LazyLock::new(spawn_agent_parameters);
    let mut parameters = PARAMETERS.clone();
    let properties = &mut parameters["properties"];
    if let Some(models) = policy.offered_models() {
        properties["model"]["enum"] = unique_nullable(models.iter().map(|m| json!(m.as_str())));
        properties["harness"]["enum"] =
            unique_nullable(models.iter().map(|m| json!(m.family().as_str())));
    }
    if policy.min_thinking.is_some() || policy.max_thinking.is_some() {
        properties["thinking"]["enum"] = unique_nullable(
            policy
                .offered_thinking()
                .into_iter()
                .map(|t| json!(t.as_str())),
        );
    }
    if policy.bounded_by_parent_thinking {
        let base = properties["thinking"]["description"]
            .as_str()
            .unwrap_or_default();
        properties["thinking"]["description"] = json!(format!(
            "{base} A subagent cannot request more effort than its spawning agent's own."
        ));
    }
    if let Some(default_model) = &policy.default_model {
        properties["harness"]["description"] = json!(format!(
            "Native agent-loop family; null defaults to {} ({}) when model is also null. A family switch selects that family's defaults.",
            default_model.as_str(),
            default_model.family()
        ));
        properties["model"]["description"] = json!(format!(
            "Model must belong to the selected harness. Null defaults to {} ({}) when harness is also null; a family switch uses its default model.",
            default_model.as_str(),
            default_model.family()
        ));
    }
    if let Some(providers) = &policy.providers {
        let offered = providers
            .iter()
            .map(|p| format!("{}/ ({})", p.name, p.about))
            .collect::<Vec<_>>()
            .join("; ");
        let base = parameters["properties"]["model"]["description"]
            .as_str()
            .unwrap_or_default();
        parameters["properties"]["model"]["description"] = json!(format!(
            "{base} A model reached through a provider is named <provider>/<model>: {offered}; list_models lists their models."
        ));
    }
    if policy.budgets {
        parameters["properties"]["budget_usd"] = json!({
            "type": ["number", "null"],
            "description": "The most, in USD, this subagent and the subagents it delegates to may spend together, at most your own budget when you have one; null bounds it only by yours. The host refuses its requests past it."
        });
        if let Some(required) = parameters["required"].as_array_mut() {
            required.push(json!("budget_usd"));
        }
    }
    parameters
}

fn spawn_agent_parameters() -> Value {
    schema(
        r##"{"type":"object","properties":{"role":{"type":"string","description":"A short role describing the subagent's specialty."},"task":{"type":"string","description":"A complete, focused task for the subagent."},"harness":{"type":["string","null"],"description":"Native agent-loop family; null inherits the parent's family. A family switch selects that family's defaults."},"model":{"type":["string","null"],"description":"Model must belong to the selected harness. Null inherits within the same family; a family switch uses its default model."},"thinking":{"type":["string","null"],"enum":["none","low","medium","high","xhigh","max",null],"description":"Reasoning override; null inherits the parent's level for the same model and uses the child model's default otherwise."},"reasoning_mode":{"type":["string","null"],"enum":["standard","pro",null],"description":"Preferred reasoning mode; null selects standard. Pro requires authority before unsupported models resolve to standard. A child's actual mode bounds its descendants."},"output_contract":{"anyOf":[{"$ref":"#/$defs/node"},{"type":"null"}],"description":"The shape of the value the subagent returns with submit_result; null returns a plain string."}},"required":["role","task","harness","model","thinking","reasoning_mode","output_contract"],"additionalProperties":false,"$defs":{"node":{"anyOf":[{"$ref":"#/$defs/object"},{"$ref":"#/$defs/array"},{"$ref":"#/$defs/string_enum"},{"$ref":"#/$defs/scalar"}]},"object":{"type":"object","properties":{"kind":{"type":"string","const":"object"},"fields":{"type":"array","items":{"$ref":"#/$defs/field"}}},"required":["kind","fields"],"additionalProperties":false},"array":{"type":"object","properties":{"kind":{"type":"string","const":"array"},"items":{"$ref":"#/$defs/node"}},"required":["kind","items"],"additionalProperties":false},"string_enum":{"type":"object","properties":{"kind":{"type":"string","const":"string_enum"},"values":{"type":"array","minItems":1,"items":{"type":"string"}}},"required":["kind","values"],"additionalProperties":false},"scalar":{"type":"object","properties":{"kind":{"type":"string","enum":["string","integer","number","boolean","null","any"]}},"required":["kind"],"additionalProperties":false},"field":{"type":"object","properties":{"name":{"type":"string"},"schema":{"$ref":"#/$defs/node"},"required":{"type":"boolean"}},"required":["name","schema","required"],"additionalProperties":false}}}"##,
    )
}

#[derive(Clone, Copy)]
enum ToolKind {
    SubmitResult,
    SendAgentMessage,
    ListModels,
    ListAgentModels,
    ListAgents,
    WaitAgent,
    InterruptAgent,
    CloseAgent,
}

struct RegistryTool {
    registry: Weak<Registry>,
    kind: ToolKind,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubmitResultArgs {
    output: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelQuery {
    #[serde(default)]
    query: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyArgs {}

impl Tool for RegistryTool {
    fn definition(&self) -> ToolDefinition {
        match self.kind {
            ToolKind::SubmitResult => memoized(SUBMIT_RESULT_TOOL, || {
                ToolDefinition::function(
                    SUBMIT_RESULT_TOOL,
                    "Submits the current child subagent turn's final JSON output. Supply only output matching the task schema. After an accepted receipt, send a brief final assistant message with no further tool calls; do not finish with an empty response. If superseded, incorporate pending instructions and submit the updated result. Invalid values can be corrected and retried.",
                    schema(r##"{"type":"object","properties":{"output":{"anyOf":[{"type":"object"},{"type":"array","items":{}},{"type":"string"},{"type":"number"},{"type":"boolean"},{"type":"null"}],"description":"The final JSON value required by this agent's output schema. Pass objects and arrays directly, not as JSON-encoded strings. Use a string only when the output schema permits a string. A JSON-encoded object or array is decoded once only if it matches the required schema; the receipt reports decoded_json_text."}},"required":["output"],"additionalProperties":false}"##),
                )
                .with_output_schema(schema(r##"{"type":"object","properties":{"accepted":{"type":"boolean"},"status":{"type":"string","enum":["accepted","superseded"]},"durable":{"type":"boolean"},"note":{"type":"string"},"next":{"type":"string"},"decoded_json_text":{"type":"boolean","const":true}},"required":["accepted","status"],"additionalProperties":false}"##))
            }),
            ToolKind::SendAgentMessage => memoized(SEND_AGENT_MESSAGE_TOOL, || {
                let mut params = schema(
                    r##"{"type":"object","properties":{"agent_id":{"type":"integer","minimum":1,"description":"The recipient from list_agents. Any non-closing agent in the same task tree can receive coordination messages."},"message":{"type":"string","minLength":1,"description":"The focused message body. The runtime enforces a 64 KiB UTF-8 limit."},"priority":{"type":"string","enum":["deferred","urgent"],"default":"deferred","description":"Urgent steers an active turn; deferred preserves turn boundaries. A queued deferred send waits for a later turn of the recipient."},"purpose":{"type":"string","enum":["delegate","coordinate","finding","question","reply"],"default":"coordinate","description":"A typed coordination intent, independent of thread correlation. Reply requires in_reply_to and reverses the referenced message direction. Delegate is restricted to agents the sender can manage."},"in_reply_to":{"type":"integer","minimum":1,"description":"Continue the referenced two-party thread without changing purpose. Non-reply messages may continue in either direction, including follow-ups to your own messages. With purpose=reply, answer a received message and reverse its direction."}},"required":["agent_id","message"],"additionalProperties":false}"##,
                );
                params["properties"]["message"]["maxLength"] = MAX_MESSAGE_BYTES.into();
                ToolDefinition::function(
                    SEND_AGENT_MESSAGE_TOOL,
                    "Sends a bounded directed message to any other agent in the same task tree. Deferred messages start an idle agent or queue for a later turn of the recipient. Do not wait in this turn for a message reply to a queued send. Urgent messages steer a running agent at its next safe model boundary. Delegate messages replace the recipient's assigned task, retain its output schema, and require management authority.",
                    params,
                )
            }),
            ToolKind::ListModels => memoized(LIST_MODELS_TOOL, || {
                ToolDefinition::function(
                    LIST_MODELS_TOOL,
                    "Lists the models this host reaches through providers, each named <provider>/<model> with the harness that runs it, and what each provider is and how it is paid. Pass one as spawn_agent's model to run a subagent on it.",
                    schema(
                        r##"{"type":"object","properties":{"query":{"type":"string","description":"Lists only the models whose name contains this, ignoring case."}},"additionalProperties":false}"##,
                    ),
                )
            }),
            ToolKind::ListAgentModels => memoized(LIST_AGENT_MODELS_TOOL, || {
                ToolDefinition::function(
                    LIST_AGENT_MODELS_TOOL,
                    "List currently available spawn_agent models, descriptions, supported reasoning efforts, defaults, and any selectable service tiers. No arguments.",
                    schema(r##"{"type":"object","properties":{},"additionalProperties":false}"##),
                )
            }),
            ToolKind::ListAgents => memoized(LIST_AGENTS_TOOL, || {
                ToolDefinition::function(
                    LIST_AGENTS_TOOL,
                    "Lists agents in the same task tree in agent_id order. Pending, running, and recoverable interrupted agents are returned by default. Set include_completed to retrieve terminal statuses and completed results in status.output. After reuse or closure, last_output retains the latest completed result. In a large tree, page with limit: the result's next_after_agent_id, present while more agents remain, is the after_agent_id of the next page.",
                    schema(
                        r##"{"type":"object","properties":{"agent_ids":{"type":"array","items":{"type":"integer","minimum":1},"description":"Lists only these agents."},"include_output":{"type":"boolean","default":true,"description":"False omits status.output and last_output and leaves completions unread."},"include_completed":{"type":"boolean","default":false,"description":"Also includes completed, failed, closed, and nonrecoverable interrupted agents."},"include_self":{"type":"boolean","default":false,"description":"Includes the calling agent for topology inspection. Self-messaging remains unavailable."},"after_agent_id":{"type":"integer","minimum":0,"description":"Lists only agents whose agent_id is greater than this one."},"limit":{"type":"integer","minimum":1,"description":"Lists at most this many agents."}},"additionalProperties":false}"##,
                    ),
                )
            }),
            ToolKind::WaitAgent => {
                let continues = self
                    .registry
                    .upgrade()
                    .is_some_and(|registry| registry.continues_root());
                let key = if continues {
                    "wait_agent continued"
                } else {
                    WAIT_AGENT_TOOL
                };
                memoized(key, || {
                    let mut description = "Waits until any requested subagent reaches a terminal status and returns a snapshot of every requested agent. The result includes pending, running, and closing agents; consumers must preserve those nonterminal agents and act only on completed, failed, interrupted, or closed entries. Each entry's status is an object; read its terminal state from status.state. Only results this caller has not yet received end the wait: already-reported terminal agents do not, so waiting again with the same IDs blocks for the next result. When every requested agent is terminal and already reported, the snapshot returns immediately; repeating that identical call errors because nothing is left to wait for. Use one call with multiple IDs instead of polling the workspace. Tasks are abbreviated. A completed entry omits status.output when this caller already received that result from an earlier wait_agent call or a completion notice; list_agents with include_completed=true returns it again.".to_owned();
                    if continues {
                        description.push_str(" Use wait_agent only while other work still needs this turn to stay alive. When the root agent has no other work and is only waiting on running direct children, end the turn instead of blocking on them: the runtime continues the root when any direct child completes, fails, or is interrupted. Subagents are not continued by their children, so a subagent keeps its turn alive until it can submit its result.");
                    }
                    ToolDefinition::function(
                        WAIT_AGENT_TOOL,
                        description,
                        schema(r##"{"type":"object","properties":{"agent_ids":{"type":"array","items":{"type":"integer","minimum":1},"minItems":1,"description":"Agent IDs returned by spawn_agent. Waiting returns when any one becomes terminal."},"timeout_ms":{"type":"integer","minimum":1,"description":"Wait in milliseconds. Defaults to 30000."}},"required":["agent_ids"],"additionalProperties":false}"##),
                    )
                    .with_output_schema(wait_agent_output_schema())
                })
            }
            ToolKind::InterruptAgent => memoized("interrupt_agent", || {
                lifecycle_definition(
                    "interrupt_agent",
                    "Interrupts an agent's active turn and every active descendant, waits for their model and tool resources to stop, and keeps the sessions reusable within the running parent runtime.",
                )
            }),
            ToolKind::CloseAgent => memoized("close_agent", || {
                lifecycle_definition(
                    "close_agent",
                    "Closes an agent and its entire descendant subtree, waiting for active model and tool resources to stop before returning. Closed agents remain inspectable within the running parent runtime but are not reusable.",
                )
            }),
        }
    }

    fn execute<'a, 'b, 'c>(
        &'a self,
        input: ToolInput,
        context: ToolContext<'b>,
    ) -> ToolCallFuture<'c, ToolResult>
    where
        'a: 'c,
        'b: 'c,
        Self: 'c,
    {
        Box::pin(self.run(input, context, false))
    }

    fn recover<'a, 'b, 'c>(
        &'a self,
        input: ToolInput,
        context: ToolContext<'b>,
    ) -> Option<ToolCallFuture<'c, Option<ToolOutput>>>
    where
        'a: 'c,
        'b: 'c,
        Self: 'c,
    {
        Some(Box::pin(async move {
            Some(answered(self.run(input, context, true).await))
        }))
    }
}

fn lifecycle_definition(name: &str, description: &str) -> ToolDefinition {
    ToolDefinition::function(
        name,
        description,
        schema(
            r##"{"type":"object","properties":{"agent_id":{"type":"integer","minimum":1,"description":"The root of the subagent subtree to stop."}},"required":["agent_id"],"additionalProperties":false}"##,
        ),
    )
}

impl RegistryTool {
    async fn run(&self, input: ToolInput, context: ToolContext<'_>, resumed: bool) -> ToolResult {
        match self.kind {
            ToolKind::SubmitResult => {
                let SubmitResultArgs { output } = input.decode_json()?;
                let registry = live_registry(&self.registry)?;
                let (outcome, durable) = registry
                    .submit_result_durably(
                        context.session_id(),
                        context.instruction_revision(),
                        output,
                        resumed,
                    )
                    .await?;
                let value = match outcome {
                    SubmissionOutcome::Accepted { decoded_json_text } => {
                        let mut receipt = json!({
                            "accepted": true,
                            "status": "accepted",
                            "durable": durable,
                            "next": "Your parent receives this result, not your final message. End the turn now with one short sentence and no tool calls.",
                        });
                        if !durable {
                            receipt["note"] = json!(
                                "Accepted in memory; not yet durable across a restart. Do not submit again."
                            );
                        }
                        if decoded_json_text {
                            receipt["decoded_json_text"] = json!(true);
                        }
                        receipt
                    }
                    SubmissionOutcome::Superseded => {
                        json!({ "accepted": false, "status": "superseded" })
                    }
                };
                Ok(ToolOutput::from_json(value, true))
            }
            ToolKind::SendAgentMessage => self.send(input, context, resumed).await,
            ToolKind::ListModels => {
                let ModelQuery { query } = input.decode_json()?;
                let query = query.unwrap_or_default().to_lowercase();
                let registry = live_registry(&self.registry)?;
                registry.load_providers().await;
                let policy = registry.spawn_policy();
                let providers: Vec<Value> = policy
                    .providers
                    .iter()
                    .flatten()
                    .map(|p| {
                        let models: Vec<Value> = p
                            .models
                            .iter()
                            .map(|m| (format!("{}/{}", p.name, m.as_str()), m.family()))
                            .filter(|(name, _)| name.to_lowercase().contains(&query))
                            .map(|(model, harness)| json!({ "model": model, "harness": harness }))
                            .collect();
                        let mut obj = json!({ "name": p.name, "about": p.about, "models": models });
                        if let Some(note) = &p.note {
                            obj["note"] = json!(note);
                        }
                        obj
                    })
                    .collect();
                Ok(ToolOutput::from_json(
                    json!({ "providers": providers }),
                    true,
                ))
            }
            ToolKind::ListAgentModels => {
                let EmptyArgs {} = input.decode_json()?;
                let registry = live_registry(&self.registry)?;
                Ok(ToolOutput::text(agent_model_listing(
                    &registry.spawn_policy(),
                )))
            }
            ToolKind::ListAgents => self.list(input, context).await,
            ToolKind::WaitAgent => self.wait(input, context, resumed).await,
            ToolKind::InterruptAgent | ToolKind::CloseAgent => {
                let TargetAgent { agent_id } = input.decode_json()?;
                let registry = live_registry(&self.registry)?;
                let agents = match self.kind {
                    ToolKind::InterruptAgent => {
                        registry.interrupt(context.session_id(), agent_id).await?
                    }
                    _ => registry.close(context.session_id(), agent_id).await?,
                };
                Ok(ToolOutput::from_json(
                    json!({ "agents": agent_reports(agents, &HashSet::new())? }),
                    true,
                ))
            }
        }
    }

    async fn send(&self, input: ToolInput, context: ToolContext<'_>, resumed: bool) -> ToolResult {
        let SendMessageTask {
            agent_id,
            message,
            priority,
            purpose,
            in_reply_to,
        } = input.decode_json()?;
        let registry = live_registry(&self.registry)?;
        if resumed {
            if let Some(receipt) = registry
                .resent_to(context.session_id(), context.call_id(), agent_id)
                .await?
            {
                return json_output(&receipt);
            }
            if registry
                .child_session_id(context.session_id(), agent_id)
                .await
                .ok()
                .is_some_and(|to| {
                    registry.facts_delivered(context.session_id(), &to, context.call_id())
                })
            {
                return json_output(&json!({ "to_agent_id": agent_id, "delivered": true }));
            }
        }
        #[cfg(not(target_family = "wasm"))]
        let receipt = registry
            .send_message(
                context.session_id(),
                Some(context.call_id()),
                agent_id,
                priority,
                purpose,
                in_reply_to,
                message,
            )
            .await?;
        #[cfg(target_family = "wasm")]
        let receipt = {
            let session_id = context.session_id().to_owned();
            let call_id = context.call_id().to_owned();
            let pending = super::platform::spawn(async move {
                registry
                    .send_message(
                        &session_id,
                        Some(&call_id),
                        agent_id,
                        priority,
                        purpose,
                        in_reply_to,
                        message,
                    )
                    .await
            });
            let _cancel = pending.abort_on_drop();
            pending
                .await
                .map_err(|_| std::io::Error::other("subagent message was cancelled"))??
        };
        json_output(&receipt)
    }

    async fn list(&self, input: ToolInput, context: ToolContext<'_>) -> ToolResult {
        let DirectoryTask {
            agent_ids,
            include_output,
            include_completed,
            include_self,
            after_agent_id,
            limit,
        } = input.decode_json()?;
        let registry = live_registry(&self.registry)?;
        let agent_ids =
            agent_ids.filter(|_| !crate::sim::mutated(crate::sim::Mutation::DirectoryIgnoresIds));
        let (agents, next_after_agent_id) = registry
            .directory_page(
                context.session_id(),
                include_completed,
                include_self,
                agent_ids,
                after_agent_id,
                limit,
            )
            .await?;
        let receipt = if include_output
            || crate::sim::mutated(crate::sim::Mutation::DirectoryObservesStatus)
        {
            registry
                .observe_listed(context.session_id(), &agents, context.call_id())
                .await
        } else {
            None
        };
        let mut directory = AgentDirectory {
            agents,
            next_after_agent_id,
        };
        let output = if include_output
            || crate::sim::mutated(crate::sim::Mutation::DirectoryIncludesOutput)
        {
            json_output(&directory)
        } else {
            for agent in &mut directory.agents {
                agent.last_output = None;
                if let AgentStatus::Completed { output } = &mut agent.status {
                    *output = Value::Null;
                }
            }
            let mut value = serde_json::to_value(directory)?;
            for row in value["agents"].as_array_mut().into_iter().flatten() {
                if let Some(status) = row["status"].as_object_mut() {
                    status.remove("output");
                }
            }
            Ok(ToolOutput::from_json(value, true))
        }?;
        Ok(match receipt {
            Some(receipt) => output.with_receipt(receipt),
            None => output,
        })
    }

    async fn wait(&self, input: ToolInput, context: ToolContext<'_>, resumed: bool) -> ToolResult {
        let WaitTask {
            agent_ids,
            timeout_ms,
        } = input.decode_json()?;
        let registry = live_registry(&self.registry)?;
        let duration = timeout_ms
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_WAIT_TIMEOUT);
        let call = WaitCall {
            call_id: context.call_id(),
            turn_id: context.turn_id(),
            deferred: context.deferred_output(),
        };
        let answered = if resumed {
            registry
                .rewait_in_turn(context.session_id(), call, &agent_ids)
                .await?
        } else {
            None
        };
        let (agents, delivered, timed_out, receipt) = match answered {
            Some(answered) => answered,
            None => {
                registry
                    .wait_in_turn(context.session_id(), call, &agent_ids, duration)
                    .await?
            }
        };
        let output = ToolOutput::from_json(
            json!({ "agents": agent_reports(agents, &delivered)?, "timed_out": timed_out }),
            true,
        );
        Ok(match receipt {
            Some(receipt) => output.with_receipt(receipt),
            None => output,
        })
    }
}

fn agent_model_listing(policy: &SpawnPolicy) -> String {
    let models = match policy.offered_models() {
        Some(models) => models.to_vec(),
        None => HarnessFamily::builtin()
            .into_iter()
            .flat_map(|f| f.models())
            .collect(),
    };
    if models.is_empty() {
        return "No picker-visible model overrides are currently loaded.".to_owned();
    }
    let parameters = spawn_agent_parameters_for(policy);
    let offered: Vec<_> = parameters["properties"]["thinking"]["enum"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t.as_str()?.parse::<Thinking>().ok())
        .collect();
    let lines = models
        .iter()
        .map(|model| {
            let description = match (model.description(), model.as_claude()) {
                (Some(d), _) => format!(" {d}"),
                (None, Some(_)) => format!(" {}.", model.display_name()),
                (None, None) => String::new(),
            };
            let default = model.default_thinking();
            let efforts = offered
                .iter()
                .filter(|t| model.supports_thinking(**t))
                .map(|t| {
                    if *t == default {
                        format!("{t} (default)")
                    } else {
                        t.to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            let efforts = if efforts.is_empty() {
                String::new()
            } else {
                format!(" Reasoning efforts: {efforts}.")
            };
            format!("- `{}`:{description}{efforts}", model.as_str())
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("Available model overrides (optional; inherited parent model is preferred):\n{lines}")
}

fn shared_tools(
    parent: AgentHandle,
    registry: &Arc<Registry>,
    code_mode: bool,
) -> Vec<Arc<dyn Tool>> {
    registry.register_handle(parent.clone());
    let reg_tool = |kind| -> Arc<dyn Tool> {
        Arc::new(RegistryTool {
            registry: Arc::downgrade(registry),
            kind,
        })
    };
    let mut tools: Vec<Arc<dyn Tool>> = vec![
        reg_tool(ToolKind::SubmitResult),
        Arc::new(SpawnAgent {
            parent: parent.clone(),
            registry: Arc::downgrade(registry),
            code_mode,
        }),
        reg_tool(ToolKind::SendAgentMessage),
        reg_tool(ToolKind::ListAgents),
        reg_tool(ToolKind::WaitAgent),
        reg_tool(ToolKind::InterruptAgent),
        reg_tool(ToolKind::CloseAgent),
    ];
    if parent.harness_family() == HarnessFamily::Codex {
        tools.push(reg_tool(ToolKind::ListAgentModels));
    }
    if registry.spawn_policy().providers.is_some() {
        tools.push(reg_tool(ToolKind::ListModels));
    }
    tools
}

pub fn install_tools<T: ToolCollection>(
    tools: T,
    parent: AgentHandle,
    registry: Arc<Registry>,
) -> Result<T, T::Error> {
    tools.add_shared_tools(shared_tools(parent, &registry, true))
}

pub fn install_direct_tools<T: ToolCollection>(
    tools: T,
    parent: AgentHandle,
    registry: Arc<Registry>,
) -> Result<T, T::Error> {
    tools.add_shared_tools(shared_tools(parent, &registry, false))
}

fn install_claude<T: ToolCollection>(
    tools: T,
    parent: AgentHandle,
    registry: Arc<Registry>,
    code_mode: bool,
) -> Result<T, T::Error> {
    tools.add_shared_tools(
        shared_tools(parent, &registry, code_mode)
            .into_iter()
            .map(|tool| Arc::new(TurnAuthority(tool)) as Arc<dyn Tool>),
    )
}

pub fn install_claude_tools<T: ToolCollection>(
    tools: T,
    parent: AgentHandle,
    registry: Arc<Registry>,
) -> Result<T, T::Error> {
    install_claude(tools, parent, registry, true)
}

pub fn install_direct_claude_tools<T: ToolCollection>(
    tools: T,
    parent: AgentHandle,
    registry: Arc<Registry>,
) -> Result<T, T::Error> {
    install_claude(tools, parent, registry, false)
}

struct TurnAuthority(Arc<dyn Tool>);

impl Tool for TurnAuthority {
    fn definition(&self) -> ToolDefinition {
        self.0.definition()
    }

    fn execute<'a, 'b, 'c>(
        &'a self,
        input: ToolInput,
        context: ToolContext<'b>,
    ) -> ToolCallFuture<'c, ToolResult>
    where
        'a: 'c,
        'b: 'c,
        Self: 'c,
    {
        let host_context = context.host_context().or(context.turn_id());
        self.0
            .execute(input, context.with_host_context(host_context))
    }

    fn recover<'a, 'b, 'c>(
        &'a self,
        input: ToolInput,
        context: ToolContext<'b>,
    ) -> Option<ToolCallFuture<'c, Option<ToolOutput>>>
    where
        'a: 'c,
        'b: 'c,
        Self: 'c,
    {
        let host_context = context.host_context().or(context.turn_id());
        self.0
            .recover(input, context.with_host_context(host_context))
    }
}

fn spawn_agent_output_schema() -> Value {
    schema(
        r##"{"type":"object","properties":{"agent_id":{"type":"integer"},"role":{"type":"string"},"model":{},"thinking":{"type":"string"},"reasoning_mode":{"type":"string","enum":["standard","pro"]},"budget_usd":{"type":"number"},"status":{"type":"object","properties":{"state":{"type":"string","const":"running"}},"required":["state"],"additionalProperties":false}},"required":["agent_id","role","status"],"additionalProperties":false}"##,
    )
}

fn wait_agent_output_schema() -> Value {
    let mut output = schema(
        r##"{"type":"object","properties":{"agents":{"type":"array","items":{"type":"object","properties":{"agent_id":{"type":"integer"},"role":{"type":"string"},"task":{"type":"string"},"parent_agent_id":{"type":["integer","null"]},"model":{},"thinking":{"type":"string"},"reasoning_mode":{"type":"string","enum":["standard","pro"]},"budget_usd":{"type":"number"},"last_output":{},"completion_revision":{"type":"integer","minimum":0}},"required":["agent_id","role","task","parent_agent_id","status"],"additionalProperties":false}},"timed_out":{"type":"boolean"}},"required":["agents","timed_out"],"additionalProperties":false}"##,
    );
    output["properties"]["agents"]["items"]["properties"]["status"] = agent_status_schema();
    output
}

fn agent_status_schema() -> Value {
    let mut variants: Vec<_> = ["pending", "running", "interrupted", "closing", "closed"]
        .into_iter()
        .map(|state| {
            json!({
                "type": "object",
                "properties": { "state": { "type": "string", "const": state } },
                "required": ["state"],
                "additionalProperties": false
            })
        })
        .collect();
    variants.push(json!({
        "type": "object",
        "properties": { "state": { "type": "string", "const": "completed" }, "output": {} },
        "required": ["state"],
        "additionalProperties": false
    }));
    variants.push(json!({
        "type": "object",
        "properties": { "state": { "type": "string", "const": "failed" }, "error": { "type": "string" } },
        "required": ["state", "error"],
        "additionalProperties": false
    }));
    json!({ "oneOf": variants })
}
