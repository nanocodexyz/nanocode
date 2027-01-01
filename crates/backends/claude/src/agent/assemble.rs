use super::*;
use crate::{
    ClaudeEnvironment, MessageThread, WireCache,
    deadline::{Reminders, Stall},
    environment::WorkingDirectory,
    instructions::default_system_blocks,
    openai_responses::is_openai_model,
    sim::{Mutation, mutated},
};
use nanocode_agent_core::ClaudeModel;
use nanocode_trace::info_span;
use std::sync::{OnceLock, atomic::AtomicUsize};

fn ensure(ok: bool, msg: &str) -> Result<()> {
    if ok { Ok(()) } else { Err(unsupported(msg)) }
}

fn wrap_named(
    handlers: &mut HashMap<String, Handler>,
    names: &[&str],
    mut f: impl FnMut(&str, Handler) -> Handler,
) {
    for &name in names {
        if let Some(h) = handlers.get_mut(name) {
            *h = f(name, h.clone());
        }
    }
}

fn wrap_hooks(name: &str, mut h: Handler, hooks: &[Arc<dyn crate::ClaudeToolHooks>]) -> Handler {
    for hook in hooks.iter().rev() {
        h = hooked_handler(name.to_owned(), h, hook.clone());
    }
    h
}

fn run_tool_search(
    catalog: &[ToolDefinition],
    input: Value,
) -> std::result::Result<ClaudeToolReply, String> {
    let fields = input
        .as_object()
        .ok_or("ToolSearch input must be an object")?;
    if fields.keys().any(|k| k != "query" && k != "max_results") {
        return Err("unsupported ToolSearch option".into());
    }
    let raw_q = fields
        .get("query")
        .and_then(Value::as_str)
        .ok_or("ToolSearch requires query")?;
    let query = raw_q.trim();
    if query.is_empty() || query.len() > 512 {
        return Err("ToolSearch query must be 1–512 bytes".into());
    }
    let limit = match fields.get("max_results") {
        None => 5,
        Some(v) => v
            .as_u64()
            .filter(|&n| n >= 1)
            .map(|n| usize::try_from(n).unwrap_or(usize::MAX))
            .ok_or("max_results must be a positive integer")?,
    };
    let sel = query.strip_prefix("select:").map(str::trim);
    let ql = query.to_lowercase();
    let refs: Vec<_> = catalog
        .iter()
        .filter(|t| {
            t.defer_loading
                && sel.map_or_else(
                    || {
                        t.name.to_lowercase().contains(&ql)
                            || t.description.to_lowercase().contains(&ql)
                    },
                    |s| s == t.name,
                )
        })
        .take(limit)
        .map(|t| json!({"type":"tool_reference","tool_name":t.name}))
        .collect();
    Ok(ClaudeToolReply::success(if refs.is_empty() {
        ToolResultContent::Text("No matching tools".into())
    } else {
        ToolResultContent::Blocks(refs)
    }))
}

pub(super) fn build(builder: ClaudeBuilder) -> Result<(Agent, AgentEvents)> {
    build_inner(builder).map(|(_, agent, events)| (agent, events))
}

pub(super) fn build_inner(mut b: ClaudeBuilder) -> Result<(Arc<State>, Agent, AgentEvents)> {
    if let Ok(m) = b.claude.model.parse::<ClaudeModel>() {
        ModelSelection::Claude(m)
            .capabilities(ModelTransport::Native)
            .check_fast_mode(b.fast_mode)?;
    }
    let session_id = match (&b.policy, &b.session_id) {
        (Some(p), _) => p.state_id().to_owned(),
        (None, Some(s)) => s.clone(),
        (None, None) => nanocode_platform::uuid_v7().to_string(),
    };
    let native_factory = Arc::new(ClaudeNativeFactory {
        recipe: ClaudeBuilder {
            session_id: None,
            restored: None,
            initial_developer_notices: Vec::new(),
            lineage: None,
            conversation_id: None,
            system_context: None,
            policy: None,
            child_journal: None,
            subagent_type: Some("general-purpose".into()),
            ..b.clone()
        },
        state: Atom::new(Weak::new()),
    });
    if let Some(factory) = &b.spawn_factory
        && let Some(dir) = factory.working_directory(&session_id)?
    {
        let ws = dir.into_os_string().into_string();
        b.workspace = ws.map_err(|p| NanocodeError::WorkspaceNotUtf8 { path: p.into() })?;
        (b.workspace_resolver, b.system_context) = (None, None);
        if let Some(r) = &mut b.restored {
            r.context = None;
            if b.upstream_context && r.has_conversation() {
                let id = "placement-working-directory";
                r.developer_notices.retain(|(k, _)| k != id);
                b.initial_developer_notices.retain(|(k, _)| k != id);
                let msg = format!(
                    "# Environment update\n - Primary working directory: {}",
                    b.workspace
                );
                b.initial_developer_notices.push((id.into(), msg));
            }
        }
        if let Some(resolve) = b.hand_environment.take() {
            let dir = b.workspace.clone();
            b.hand_environment = Some(Arc::new(move |sid| {
                resolve(sid).map(|e| e.working_directory(dir.clone()))
            }));
        }
        if let Some(env) = b.environment.take() {
            b.environment = Some(env.working_directory(b.workspace.clone()));
        }
    }
    let root_sid = b
        .lineage
        .as_ref()
        .map_or(session_id.as_str(), |l| l.root_session_id.as_str());
    let mut handle = AgentHandle::new(
        Arc::<str>::from(session_id.as_str()),
        ModelSelection::new(HarnessFamily::Claude, b.claude.model.clone()),
        native_factory.clone(),
    )
    .with_root_session_id(root_sid)
    .with_origin(b.lineage.as_ref().map_or(Origin::Root, |l| l.origin))
    .with_native_model_id(b.claude.model.as_str())
    .with_child_journal(b.child_journal.clone());
    if let Some(f) = &b.spawn_factory {
        handle = handle.with_spawn_factory(f.clone());
    }
    let mut tc = if let Some(factory) = &b.tools_factory {
        let mut native = factory(handle.clone())?;
        b.client_tool_search |= native.custom_tool_search;
        b.tools.extend(std::mem::take(&mut native.tools));
        b.dynamic_tools.extend(std::mem::take(&mut native.dynamic));
        b.tools_ready
            .extend(std::mem::take(&mut native.tools_ready));
        native
    } else {
        ClaudeTools::default()
    };
    let valid_limits = !b.claude.model.trim().is_empty()
        && b.max_tokens != Some(0)
        && b.context_window_tokens != 0
        && b.auto_compact_window_tokens != Some(0);
    ensure(valid_limits, "Claude model and max_tokens must be nonempty")?;
    ensure(
        b.max_tokens.is_some() || model_max_tokens(&b.claude.model).is_some(),
        "Unknown Claude model: configure max_tokens explicitly",
    )?;
    let bad_sys = b.system_blocks.as_ref().is_some_and(|bs| {
        bs.is_empty()
            || bs.iter().any(|x| {
                x.get("type").and_then(Value::as_str) != Some("text")
                    || x.get("text").and_then(Value::as_str).is_none()
            })
    });
    ensure(
        !bad_sys,
        "system_blocks must be nonempty Claude text blocks",
    )?;
    if b.upstream_context {
        nanocode_sync::sort::sort_by(&mut b.tools, |(l, _), (r, _)| {
            let lu = crate::upstream::tool_definition(&l.name).is_some();
            let ru = crate::upstream::tool_definition(&r.name).is_some();
            ru.cmp(&lu).then_with(|| {
                if lu {
                    l.name.cmp(&r.name)
                } else {
                    std::cmp::Ordering::Equal
                }
            })
        });
    }
    let server_search = b
        .server_tools
        .iter()
        .any(|t| t.kind.starts_with("tool_search_tool_"));
    let (mut handlers, mut definitions) = (HashMap::new(), Vec::new());
    for (def, h) in b.tools {
        ensure(
            !def.defer_loading || b.client_tool_search || server_search,
            "deferred Claude tool needs client_tool_search",
        )?;
        ensure(
            !def.name.trim().is_empty() && handlers.insert(def.name.clone(), h).is_none(),
            "duplicate or empty Claude tool name",
        )?;
        definitions.push(def);
    }
    let discovered = Arc::new(Atom::new(HashSet::<String>::new()));
    ensure(
        !tc.custom_tool_search || handlers.contains_key("ToolSearch"),
        "custom_tool_search requires a ToolSearch handler",
    )?;
    if b.client_tool_search && !tc.custom_tool_search {
        let reserved =
            handlers.contains_key("ToolSearch") || handlers.contains_key("DeferredToolPlaceholder");
        ensure(!reserved, "reserved Claude discovery tool name")?;
        let catalog = definitions.clone();
        handlers.insert(
            "ToolSearch".into(),
            Arc::new(move |input, _| {
                let cat = catalog.clone();
                Box::pin(async move { run_tool_search(&cat, input) })
            }),
        );
        handlers.insert(
            "DeferredToolPlaceholder".into(),
            Arc::new(|_, _| {
                Box::pin(async {
                    Err("DeferredToolPlaceholder is not callable; use ToolSearch".into())
                })
            }),
        );
        let mk = |name: &str, description: &str, schema: Value| ToolDefinition {
            name: name.into(),
            description: description.into(),
            input_schema: schema.into(),
            strict: None,
            defer_loading: false,
            cache_control: None,
        };
        definitions.push(mk(
            "ToolSearch",
            "Find deferred tools by name or purpose; use select:ToolName for an exact match.",
            json!({"type":"object","properties":{"query":{"type":"string"},"max_results":{"type":"integer","minimum":1}},"required":["query"],"additionalProperties":false}),
        ));
        definitions.push(mk(
            "DeferredToolPlaceholder",
            "Placeholder for deferred tools; call ToolSearch to load one.",
            json!({"type":"object","properties":{}}),
        ));
    }
    for (name, h) in &mut handlers {
        *h = wrap_hooks(name, h.clone(), &b.tool_hooks);
    }
    if b.tool_repair {
        wrap_named(&mut handlers, &["Bash"], |_, h| repair::bash_handler(h));
    }
    if let Some(adapter) = &b.tools_adapter {
        ensure(
            b.server_tools.is_empty(),
            "client tool adapters cannot wrap server tools",
        )?;
        let dynamic = std::mem::take(&mut b.dynamic_tools)
            .into_iter()
            .map(|factory| {
                let hooks = b.tool_hooks.clone();
                Arc::new(move || {
                    let mut cat = factory();
                    for (d, h) in &mut cat.tools {
                        *h = wrap_hooks(&d.name, h.clone(), &hooks);
                    }
                    cat
                }) as DynamicToolsFactory
            })
            .collect();
        let tools = definitions
            .drain(..)
            .map(|d| {
                let h = handlers.remove(&d.name).expect("validated tool handler");
                (d, h)
            })
            .collect();
        let catalog = ClaudeTools {
            tools,
            dynamic,
            tools_ready: std::mem::take(&mut b.tools_ready),
            cells: std::mem::take(&mut tc.cells),
            nested_tools: tc.nested_tools.clone(),
            recovery: tc.recovery.clone(),
            abandon: tc.abandon.clone(),
            ..ClaudeTools::default()
        };
        let adapted = adapter(catalog)?;
        (tc.nested_tools, tc.recovery, tc.abandon) =
            (adapted.nested_tools, adapted.recovery, adapted.abandon);
        for (def, h) in adapted.tools {
            let ok = !def.name.is_empty()
                && def.input_schema.is_object()
                && handlers.insert(def.name.clone(), h).is_none();
            ensure(ok, "invalid or duplicate adapted Claude tool")?;
            definitions.push(def);
        }
        b.dynamic_tools = adapted.dynamic;
        b.tools_ready.extend(adapted.tools_ready);
        tc.adapter_cleanup.extend(adapted.adapter_cleanup);
        tc.adapter_shutdown.extend(adapted.adapter_shutdown);
        tc.code_turn_cleanup.extend(adapted.code_turn_cleanup);
        tc.code_turn_preempt.extend(adapted.code_turn_preempt);
        tc.code_turn_settle.extend(adapted.code_turn_settle);
        tc.code_quiet.extend(adapted.code_quiet);
        tc.cells.extend(adapted.cells);
        tc.agent_bound.extend(adapted.agent_bound);
        tc.turn_hold.extend(adapted.turn_hold);
        tc.round_notices.extend(adapted.round_notices);
        tc.working_directory = adapted.working_directory.or(tc.working_directory);
        b.client_tool_search = false;
    }
    if let Some(d) = b.deadline {
        for (name, h) in &mut handlers {
            *h = deadline_handler(name.clone(), h.clone(), d);
        }
    }
    if let (Some(d), Some(p)) = (b.deadline, b.yield_share) {
        wrap_named(&mut handlers, &["exec", "wait"], |k, h| {
            yield_share_handler(k.into(), h, d, p)
        });
    }
    if b.tool_repair {
        wrap_named(&mut handlers, &["exec"], |_, h| repair::exec_handler(h));
    }
    if let Some(floor) = b.yield_floor {
        wrap_named(&mut handlers, &["exec", "wait"], |k, h| {
            yield_floor_handler(k.into(), h, floor)
        });
    }
    if let Some(every) = b.stall_nudge {
        let stall = Arc::new(Stall::new(every));
        wrap_named(&mut handlers, &["exec", "wait", "Bash"], |_, h| {
            stall_nudge_handler(h, stall.clone(), b.deadline)
        });
    }
    let async_cells = if b.async_tools {
        async_tools::install(
            &mut definitions,
            &mut handlers,
            &mut b.dynamic_tools,
            &b.tool_hooks,
            &mut tc.cells,
            b.async_tool_yield,
        )
    } else {
        None
    };
    definitions
        .iter_mut()
        .for_each(super::canonicalize_tool_schema);
    let mut names: HashSet<_> = handlers.keys().map(String::as_str).collect();
    for t in &b.server_tools {
        ensure(
            !t.kind.is_empty() && !t.name.is_empty() && names.insert(&t.name),
            "duplicate or empty Claude server tool name/type",
        )?;
    }
    if async_cells.is_some() {
        b.server_tools.push(ServerToolDefinition::async_wait(None));
    }
    ensure(
        !b.session_id.as_ref().is_some_and(|s| s.trim().is_empty()),
        "Claude session ID must not be empty",
    )?;
    let bad_sid = matches!((&b.session_id, &b.policy), (Some(s), Some(p)) if s != p.state_id());
    ensure(
        !bad_sid,
        "durable Claude session ID must equal the policy state ID",
    )?;
    let restore_span = info_span!(target: "nanocode", "claude.build.restore").entered();
    let mut restored = b.restored.map(|r| *r).unwrap_or_default();
    restored
        .developer_notices
        .extend(std::mem::take(&mut b.initial_developer_notices));
    let stopped = info_span!(target: "nanocode", "claude.build.stopped").in_scope(|| {
        stopped_background_notices(
            &session_id,
            &restored.conversation.messages,
            &restored.developer_notices,
        )
    });
    restored.developer_notices.extend(stopped);
    let kept_prefix = restored
        .context
        .as_ref()
        .filter(|k| {
            !mutated(Mutation::BuildMismatchDropsPrefix)
                || (k.build.is_some() && k.build == crate::environment::build())
        })
        .filter(|_| {
            restored
                .model
                .as_deref()
                .is_none_or(|m| m == b.claude.model)
        })
        .and_then(|k| {
            k.prefix
                .clone()
                .or_else(|| k.template.as_deref().and_then(crate::durability::prefix))
        })
        .filter(|k| durable::is_code_only_catalog(&k.tools) == b.code_only);
    match (&mut restored.context, &mut restored.conversation.deferred) {
        (Some(k), _) if kept_prefix.is_some() => k.prefix.clone_from(&kept_prefix),
        (_, Some(d)) => d.strip_on_restore(),
        _ => info_span!(target: "nanocode", "claude.build.strip")
            .in_scope(|| strip_tool_changes(&mut restored.conversation.messages)),
    }
    let c = &restored.conversation;
    let accepted_turns = u64::from(
        !c.messages.is_empty()
            || !c.summary.is_empty()
            || !c.admitted_tool_ids.is_empty()
            || !c.recovery_notices.is_empty()
            || c.previous_message_id.is_some()
            || c.deferred.is_some_and(durable::Deferred::holds_messages),
    );
    #[cfg(not(target_family = "wasm"))]
    if let Some(tasks) = &restored.tasks {
        let board = b
            .task_board
            .as_ref()
            .ok_or_else(|| unsupported("restoring Claude task state requires the task board"))?;
        board.restore(tasks.clone()).map_err(provider_error)?;
    }
    #[cfg(target_family = "wasm")]
    ensure(
        restored.tasks.is_none(),
        "Claude task restoration requires a native target with tools and a task board",
    )?;
    let lineage = b
        .lineage
        .or_else(|| restored.lineage.clone())
        .unwrap_or_else(|| Lineage::root(session_id.as_str()));
    let conversation_id = b
        .conversation_id
        .or_else(|| restored.conversation_id.clone())
        .unwrap_or_else(|| session_id.clone());
    discovered.set(restored.discovered.clone());
    let clone_span = info_span!(target: "nanocode", "claude.build.clone").entered();
    let mut rb = restored.clone();
    (rb.lineage, rb.conversation_id) = (Some(lineage.clone()), Some(conversation_id.clone()));
    let round_boundary = Arc::new(rb);
    drop((clone_span, restore_span));
    let (runtime, events) = BackendRuntime::new(session_id.clone());
    let runtime = runtime.with_lineage(lineage.clone());
    let session_events = runtime.events();
    let system_blocks = b.system_blocks.map(Arc::new).or_else(|| {
        b.system.is_empty().then(|| {
            default_system_blocks(
                b.code_only,
                &b.claude.model,
                b.codesign,
                b.upstream_context,
                b.headless,
            )
        })
    });
    let kept_context = restored.context.clone();
    let mn = &b.claude.model;
    let skip_codesign = b.codesign
        && (mn.starts_with("claude-opus-")
            || mn.starts_with("claude-sonnet-")
            || mn.starts_with("claude-fable-")
            || is_openai_model(mn))
        && b.late_finish_check.is_none()
        && b.finish_check_min_requests.is_none();
    let finish_check = b.finish_check
        || b.finish_ambiguity
        || b.finish_tool_truth
        || b.finish_held_out
        || b.finish_adversarial
        || b.finish_margin
        || b.finish_retries.is_some()
        || !(b.skip_finish_check || skip_codesign);
    let p_ref = b.policy.as_deref();
    let memory_budget = p_ref
        .and_then(ClaudeExecutionPolicy::memory_budget)
        .filter(nanocode_sync::Budget::is_bounded);
    let facts_only = p_ref
        .and_then(ClaudeExecutionPolicy::facts)
        .is_some_and(crate::durability::ClaudeFacts::facts_only);
    let wire_cache = WireCache::default();
    if let Some(store) = &b.wire_chunk_store {
        wire_cache.set_chunk_store(Arc::clone(store));
    }
    if let Some(seed) = b.folded_wire_seed.clone() {
        wire_cache.plant_seed(seed, !mutated(Mutation::WireSeedUnverified));
        if let Some(body) = b.folded_wire_body.clone() {
            wire_cache.plant_wire_body(body);
        }
    }
    #[cfg(not(nanocode_gates_only))]
    match (&b.policy, &memory_budget) {
        (Some(p), Some(bud)) if p.pages_messages() => wire_cache.plan_bodies(Some(Arc::new(
            durable::StoredRecords::new(Arc::clone(p), bud.clone()),
        ))),
        _ if b.plan_request_bodies => wire_cache.plan_bodies(None),
        _ => {}
    }
    #[cfg(nanocode_gates_only)]
    if b.plan_request_bodies {
        wire_cache.plan_bodies(None);
    }
    let uses_sub = b.claude.client.uses_subscription();
    let cache_key = if mutated(Mutation::OpenAiForkChangesCacheKey) || conversation_id.is_empty() {
        session_id.as_str()
    } else {
        conversation_id.as_str()
    };
    let client = b
        .claude
        .client
        .bind_subscription_session(&session_id)
        .with_prompt_cache_key(cache_key);
    let message_thread = b.message_threads.then(|| {
        let conv = &restored.conversation;
        if !mutated(Mutation::MessageThreadNotRestored)
            && let Some(prev) = conv.previous_message_id.as_ref().filter(|s| !s.is_empty())
            && let Some(len) = conv
                .messages
                .iter()
                .rposition(|m| m.role() == Role::Assistant)
                .map(|i| i + 1)
        {
            Atom::new(MessageThread::restored(prev.clone(), len))
        } else {
            Atom::default()
        }
    });
    let one_hr = b.cache_one_hour
        || (!b.cache_one_hour_explicit
            && uses_sub
            && !mutated(Mutation::SubscriptionDropsDefaultOneHourCache));
    let held = if facts_only {
        restored.conversation.messages.len()
    } else {
        0
    };
    let rem = if b.stop_at_target {
        Reminders::stopping_at_target
    } else {
        Reminders::new
    };
    let images = if facts_only && !mutated(Mutation::ImagesKeptAsBlobs) {
        b.images.inlined()
    } else {
        b.images
    };
    let wire_lineage = WireLineage {
        list: history::fresh_list_id(),
        edits: 1,
        ..Default::default()
    };
    let state = Arc::new(State {
        session_events,
        subagent_type: b.subagent_type,
        subagent_type_resolver: b.subagent_type_resolver,
        lifecycle_opened: Atom::default(),
        client,
        model: b.claude.model,
        max_tokens: b.max_tokens,
        effort: Atom::new(b.effort),
        automatic_cache: b.automatic_cache,
        cache_one_hour: AtomicBool::new(one_hr),
        cache_one_hour_explicit: b.cache_one_hour_explicit,
        requested: Atom::default(),
        requested_at: AtomicU64::new(kept_context.as_ref().map_or(0, |c| c.requested)),
        parking: parked::Parking::default(),
        thinking_mode: AtomicThinkingMode::new(b.thinking_mode),
        keep_thinking: b.keep_thinking,
        thinking_retention: b.thinking_retention,
        fast_mode: AtomicBool::new(b.fast_mode),
        message_diagnostics: b.message_diagnostics,
        tool_input_deltas: b.tool_input_deltas,
        hedging: b.hedging,
        message_thread,
        omit_custom_model_thinking: b.omit_custom_model_thinking,
        refusal_continuations: b.refusal_continuations,
        output_continuations: b.output_continuations,
        omit_media_on_empty_cut: b.omit_media_on_empty_cut,
        refusal_fallback_scope: b.refusal_fallback_scope,
        steer_preempts_model: b.steer_preempts_model,
        wire_cache,
        context_window_tokens: b.context_window_tokens,
        auto_compact_window_tokens: b.auto_compact_window_tokens,
        auto_compact_token_limit: Atom::default(),
        images,
        blob_sizes: Atom::default(),
        session_id,
        lineage,
        conversation_id,
        workspace: b.workspace,
        workspace_resolver: b.workspace_resolver,
        hand_environment: b.hand_environment,
        child_workspace_init: b.child_workspace_init,
        system_resolver: b.system_resolver,
        host_context: b.host_context,
        system: b.system,
        system_blocks,
        system_value: OnceLock::new(),
        tools: definitions,
        adapter_cleanup: tc.adapter_cleanup,
        adapter_shutdown: tc.adapter_shutdown,
        code_turn_cleanup: tc.code_turn_cleanup,
        code_turn_preempt: tc.code_turn_preempt,
        code_turn_settle: tc.code_turn_settle,
        code_quiet: tc.code_quiet,
        cells: tc.cells,
        turn_hold: tc.turn_hold,
        round_notices: tc.round_notices,
        deadline: b.deadline.map(rem),
        headless: b.headless,
        brief_final: b.brief_final,
        brief_finish: b.brief_finish,
        escalation: b.escalation,
        fold_finish: b.fold_finish,
        lean_cells: b.lean_cells,
        low_effort_rounds: b.low_effort_rounds,
        persist_finish: b.persist_finish,
        persistence_nudge: b.persistence_nudge,
        codesign: b.codesign,
        finish_ambiguity: b.finish_ambiguity,
        finish_tool_truth: b.finish_tool_truth,
        finish_held_out: b.finish_held_out,
        finish_adversarial: b.finish_adversarial,
        finish_margin: b.finish_margin,
        finish_check,
        late_finish_check: b.late_finish_check,
        finish_check_min_requests: b.finish_check_min_requests,
        finish_retries: b.finish_retries,
        result_effort: b.result_effort,
        stop_at_target: b.stop_at_target,
        tool_result_tokens: b.tool_result_tokens,
        working_directory: tc.working_directory.map(WorkingDirectory::new),
        nested_tools: tc.nested_tools,
        recovery: tc.recovery,
        abandon: tc.abandon,
        dynamic_tools: b.dynamic_tools,
        tools_ready: b.tools_ready,
        tool_hooks: b.tool_hooks,
        server_tools: b.server_tools,
        async_cells,
        handlers,
        discovered,
        client_tool_search: b.client_tool_search,
        upstream_context: b.upstream_context,
        code_only: b.code_only,
        parallel_tools: b.parallel_tools,
        parallel_safe_tools: b.parallel_safe_tools,
        developer_notices: Atom::new(restored.developer_notices),
        persistence_ready: Notify::new(),
        #[cfg(not(nanocode_gates_only))]
        paging: Slot::default(),
        words: Slot::default(),
        facts_head: Slot::default(),
        facts_held: AtomicUsize::new(held),
        summary_refused: AtomicBool::new(restored.conversation.summary_refused),
        wire_sent: Slot::default(),
        wire_lineage: Atom::new(wire_lineage),
        wire_traits: Slot::default(),
        wire_checks: Slot::default(),
        held: Slot::default(),
        held_lists: Slot::default(),
        round_lists: Slot::default(),
        cursor_lists: Slot::default(),
        held_response: Slot::default(),
        memory_budget,
        conversation: Desk::spawn(restored.conversation)?,
        round_boundary: Atom::new(round_boundary),
        boundary_spare: Slot::default(),
        side_view: Atom::default(),
        side_spares: Slot::default(),
        side_request: Atom::default(),
        kept: Atom::default(),
        keeping: AtomicBool::new(false),
        kept_changed: Arc::new(Notify::new()),
        refreshes: AtomicU64::new(0),
        refreshed: Atom::default(),
        this: OnceLock::new(),
        context: OnceLock::new(),
        given_context: b.system_context,
        fixed_date: b
            .environment
            .as_ref()
            .is_some_and(ClaudeEnvironment::fixes_date),
        environment: b.environment,
        kept_context,
        folded_system: b.folded_system,
        kept_prefix: Atom::new(kept_prefix),
        sent_prefix: Atom::default(),
        offered: OnceLock::new(),
        boundary_stale: AtomicBool::new(false),
        policy: b.policy,
        session: OnceLock::new(),
        idle: Notify::new(),
        attempts: AtomicUsize::new(0),
        admission_order: AtomicU64::new(0),
        waiters: Atom::default(),
        compaction_cancel: Atom::default(),
        #[cfg(not(target_family = "wasm"))]
        task_board: b.task_board,
        cancellations: Atom::default(),
        life: AgentLife::new(),
        accepted_turns: AtomicU64::new(accepted_turns),
        steering: OnceLock::new(),
        live_nested_starts: Atom::default(),
        code_call_summaries: Atom::default(),
    });
    native_factory.state.set(Arc::downgrade(&state));
    let _ = state.this.set(Arc::downgrade(&state));
    let weak = Arc::downgrade(&state);
    let steer: Steer = Arc::new(move |text| {
        let weak = weak.clone();
        Box::pin(async move {
            let Some(state) = weak.upgrade() else {
                return false;
            };
            let owner = Arc::clone(&state);
            let res = state
                .steering()
                .run(move |turns| {
                    Box::pin(async move {
                        let (_, turn) = turns
                            .iter_mut()
                            .filter(|(_, t)| t.accepting)
                            .min_by_key(|(k, _)| k.0)?;
                        Some(owner.steer_turn(turn, None, text.into()).await)
                    })
                })
                .await;
            matches!(res, Ok(Some(Ok(()))))
        })
    });
    if state.client.can_preconnect() {
        let client = state.client.clone();
        spawn_task(Box::pin(async move { drop(client.preconnect().await) }));
    }
    let agent = runtime.bind(Driver {
        state: Arc::clone(&state),
        handle,
    });
    for bound in &tc.agent_bound {
        bound(&agent, &steer);
    }
    Ok((state, agent, events))
}
