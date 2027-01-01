use super::*;
use super::{
    AgentEventKind as EK, CompactionMode as CM, ContentBlock as CB, StartedToolCall as STC,
    ToolResultContent as TRC,
};
use crate::sim::{Mutation as M, mutated};
use crate::{ClaudeLifecycleDecision as Dec, ClaudeLifecycleEvent as Ev, Effort, OutputConfig};
use nanocode_platform::elapsed;
use serde_json::json;
use std::borrow::Cow;

fn user_text(text: impl Into<String>) -> HistoryMessage {
    Message::text(Role::User, text).into()
}

fn inv_req(msg: impl Into<String>) -> NanocodeError {
    NanocodeError::InvalidRequest(msg.into())
}

pub(super) fn call_tool<'a>(
    state: &'a State,
    id: &'a str,
    name: &'a str,
    input: (Value, Option<nanocode_sync::SharedStr>),
    handler: &'a Handler,
    events: &'a AgentEventPublisher,
    control: (&'a Cursor, &'a Cancellation, Option<ClaudeToolReply>, bool),
) -> AgentFuture<'a, Result<ContentBlock>> {
    Box::pin(async move {
        let (cursor, cancel, recovered, cell) = control;
        let (input, recorded) = input;
        let idx = cursor.index;
        let mk = |arguments| event::ToolCall {
            call_id: id,
            tool: name,
            arguments,
            model_call_index: idx,
            parent_call_id: None,
            truncated: None,
            original_bytes: None,
        };
        let shared = recorded.as_ref().is_some_and(|rec| {
            let ev = mk(Cow::Owned(event::spliced_arguments()));
            state.emit_shared(events, EK::ToolCall, ev, rec)
        });
        if !shared {
            state.emit(events, EK::ToolCall, mk(Cow::Borrowed(&input)));
        }
        let began = nanocode_platform::now();
        let mut started = STC {
            state,
            events,
            id,
            name,
            began,
            open: true,
        };
        let mut inv = state.invocation(id, events, cursor);
        inv.recorded_input = recorded;
        let mut live = LiveNestedCalls {
            state,
            events,
            model_call_index: idx,
            fallback_parent: id,
            open: Vec::new(),
            completed: HashSet::new(),
            unknown: Vec::new(),
        };
        let is_code = matches!(name, "exec" | "wait");
        if recovered.is_none() {
            state
                .fact_intent(cursor.operation.as_deref(), id, cell)
                .await?;
        }
        let mut stopped = false;
        let outcome = if let Some(reply) = recovered {
            Ok(reply)
        } else if is_code {
            let (tx, mut rx) = nanocode_sync::mpsc::unbounded_channel();
            let stopper = tx.clone();
            inv.progress = Some(ClaudeToolProgress(tx));
            let mut call = handler(input, inv);
            let done = loop {
                nanocode_sync::select! {
                    Some(u) = rx.recv() => live.publish(u),
                    out = &mut call => break Some(out),
                    () = cancel.cancelled() => {
                        if cancel.stopped() {
                            let msg = STC::session_stopped(elapsed(began));
                            return Ok(CB::tool_result_content(id, TRC::Text(msg), true));
                        }
                        break None;
                    }
                }
            };
            while let Ok(u) = rx.try_recv() {
                live.publish(u);
            }
            if let Some(out) = done {
                out
            } else {
                drop(call);
                stopped = true;
                let (mut unknown, mut partial) = (false, Vec::new());
                let stop = state.stop_code_cells(&stopper);
                drop(stopper);
                let mut stop = std::pin::pin!(stop);
                let mut on_upd = |u: ClaudeNestedToolUpdate| {
                    unknown |= u.outcome_unknown();
                    if let ClaudeNestedToolUpdate::Terminated { call_id, output } = &u {
                        partial.push((call_id.clone(), output.clone()));
                    }
                    live.publish(u);
                };
                loop {
                    nanocode_sync::select! {
                        Some(u) = rx.recv() => on_upd(u),
                        () = &mut stop => break,
                    }
                }
                while let Ok(u) = rx.try_recv() {
                    on_upd(u);
                }
                unknown |= !live.open.is_empty();
                let base = unknown
                    .then_some(STC::STOPPED_UNKNOWN)
                    .unwrap_or(STC::STOPPED);
                let mut text = base.to_owned();
                if let Some((_, out)) = partial
                    .iter()
                    .find(|(o, _)| o == id)
                    .or_else(|| (name == "wait").then(|| partial.first()).flatten())
                {
                    text.push_str(" Output before it stopped:\n");
                    text.push_str(out);
                }
                Ok(ClaudeToolReply::success(TRC::Text(text)))
            }
        } else {
            handler(input, inv).await
        };
        let (mut content, mut err, mut metadata, sr) = match outcome {
            Ok(r) => (r.content, r.is_error, r.metadata, r.structured_result),
            Err(r) => {
                live.settle_unknown();
                if r == ClaudeTools::HOST_INTERRUPTED {
                    return Err(durable::recovery_error(
                        "Claude tool host execution interrupted",
                    ));
                }
                (TRC::Text(r), true, None, None)
            }
        };
        if stopped
            && let Some(CB::ToolResult {
                content: c,
                is_error: e,
                ..
            }) = state.abandoned(id).await?
        {
            content = c;
            err = e.unwrap_or(false);
        }
        let dur = u64::try_from(elapsed(began).as_nanos()).ok();
        let res = crate::prompt::ImageResolution::of(&cursor.template.model);
        images::prepare_tool_images_tracking(
            &mut content,
            res,
            &state.images,
            Some(&state.blob_sizes),
        )
        .await?;
        let sr =
            sr.filter(|v| !matches!((&content, v), (TRC::Text(t), Value::String(s)) if t == s));
        if is_code
            && let Some(calls) = metadata
                .as_mut()
                .and_then(|v| v.pointer_mut("/_nanocode_code/calls"))
                .and_then(Value::as_array_mut)
        {
            for c in calls.iter_mut().filter_map(Value::as_object_mut) {
                let dup = c.get("output").and_then(Value::as_str).is_some_and(|t| {
                    c.get("structured_result")
                        .is_some_and(|r| r.is_object() && t == r.to_string())
                });
                if dup {
                    c.remove("output");
                    c.insert("output_from_structured".into(), true.into());
                }
            }
        }
        let (meta, sr_ref) = (metadata.as_ref(), sr.as_ref());
        state
            .fact_result(id, &content, err, meta, Some(name), dur, sr_ref)
            .await?;
        started.open = false;
        let err = err || stopped;
        let cm = meta.and_then(|v| v.get("_nanocode_code"));
        let cc = cm.and_then(|c| c["calls"].as_array());
        if is_code && let (Some(code), Some(calls)) = (cm, cc) {
            let parent = json!(code.get("origin_call_id"));
            for c in calls {
                if !c["call_id"]
                    .as_str()
                    .is_some_and(|k| live.completed.contains(k))
                {
                    state.publish_nested_receipt(events, idx, c, &parent);
                }
            }
        }
        if cm.is_some_and(|c| c["running"].as_bool() != Some(false)) {
            live.release_running();
        }
        live.settle_unknown();
        if is_code {
            let mut cs: Vec<_> = cc
                .into_iter()
                .flatten()
                .filter_map(nested_call_summary)
                .collect();
            cs.append(&mut live.unknown);
            if !cs.is_empty() {
                state.code_call_summaries.update(|s| {
                    s.insert(id.to_owned(), cs.clone());
                });
            }
        }
        let lim = state
            .rounds
            .tool_result_tokens
            .map_or(TOOL_RESULT_TOKEN_LIMIT, std::num::NonZeroU64::get);
        let (content, orig) = match name {
            "Read" => (content, None),
            "exec" | "wait" => bound_tool_result(content, lim),
            _ => bound_tool_result(content, DIRECT_TOOL_RESULT_TOKEN_LIMIT),
        };
        let trunc = cm.and_then(|c| c["truncated"].as_bool()).unwrap_or(false);
        let s = if err { "failed" } else { "completed" };
        let status = if stopped { "cancelled" } else { s };
        let duration_ns = elapsed(began).as_nanos().min(u128::from(u64::MAX)) as u64;
        let call = event::Call {
            call_id: id,
            tool: name,
            status,
            duration_ns,
        };
        let ev = event::ToolResult::new(call, &content, orig, trunc, sr_ref, meta);
        state.emit(events, EK::ToolResult, ev);
        match super::async_tools::result(state, (events, cursor), id, name, content, err, meta) {
            Ok(block) => Ok(block),
            Err(content) => Ok(CB::ToolResult {
                tool_use_id: id.to_owned(),
                content,
                is_error: (err || name == "Bash").then_some(err),
                extra: std::collections::BTreeMap::new(),
            }),
        }
    })
}

#[derive(Serialize)]
struct Packed<'a> {
    messages: &'a [HistoryMessage],
    system: Option<&'a Arc<Value>>,
    tools: &'a [ClaudeToolSpec],
}

struct Utf16Counter(u64);

impl std::io::Write for Utf16Counter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += utf16_units(buf) as u64;
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) fn packed_tokens(
    system: Option<&Arc<Value>>,
    tools: &[ClaudeToolSpec],
    messages: &[HistoryMessage],
) -> u64 {
    let mut counter = Utf16Counter(0);
    let packed = Packed {
        messages,
        system,
        tools,
    };
    serde_json::to_writer(&mut counter, &packed).expect("a packed context encodes");
    counter.0.div_ceil(4)
}

const AUTO_COMPACT_KEEP_RECENT_TOKENS: u64 = 20_000;
const AUTO_COMPACT_MIN_SUMMARIZED_MESSAGES: usize = 4;

pub(super) fn auto_compact_retain_start(messages: &[HistoryMessage]) -> Option<usize> {
    if messages.len() <= AUTO_COMPACT_MIN_SUMMARIZED_MESSAGES {
        return None;
    }
    let (mut kept, mut best) = (0_u64, None);
    for i in (AUTO_COMPACT_MIN_SUMMARIZED_MESSAGES..messages.len()).rev() {
        let m = &messages[i];
        kept = kept.saturating_add((m.json_len() as u64).div_ceil(4));
        if kept > AUTO_COMPACT_KEEP_RECENT_TOKENS {
            return best;
        }
        if m.user_turn_start() {
            return Some(i);
        }
        if m.role() == Role::Assistant && messages[i - 1].role() != Role::Assistant {
            best = Some(i);
        }
    }
    best
}

fn server_compaction_history(
    block: ContentBlock,
    mut retained: Vec<HistoryMessage>,
    resume: bool,
    unfinished: bool,
) -> Vec<HistoryMessage> {
    let um = |content| {
        HistoryMessage::from(Message {
            role: Role::User,
            content,
            output_config: None,
        })
    };
    let has_ret = !retained.is_empty();
    let mut summary = vec![block];
    if !has_ret && resume {
        summary.push(CB::text(COMPACT_RESUME));
    }
    let mut kept = vec![um(summary)];
    kept.append(&mut retained);
    if !has_ret || unfinished {
        return kept;
    }
    let mut content = vec![CB::text(COMPACT_KEPT)];
    if resume {
        content.insert(0, CB::text(COMPACT_RESUME));
    }
    let at = mutated(M::CompactionPrependsResume)
        .then_some(1)
        .unwrap_or(kept.len());
    kept.insert(at, um(content));
    kept
}

pub(super) fn summarize_locked<'a>(
    state: &'a State,
    context: &'a mut Conversation,
    cancel: &'a Cancellation,
    mode: CompactionMode<'a>,
    cursor: &'a Cursor,
    step: &'a str,
) -> AgentFuture<'a, Result<Usage>> {
    Box::pin(async move {
        let ctx = context;
        let notices = ctx.recovery_notices.len();
        state.load_all(&[&ctx.messages]).await?;
        let mut msgs = ctx.packed_messages();
        if msgs.is_empty() {
            return Err(unsupported("Claude cannot compact empty history"));
        }
        let op = cursor.operation.as_deref().unwrap_or_default();
        if !mutated(M::CompactionUnrendered) {
            state.render_round(op, &msgs).await?;
        }
        let manual = matches!(mode, CM::Manual(_));
        let trigger = if manual { "manual" } else { "auto" };
        let instr = match mode {
            CM::Manual(i) if !mutated(M::CompactionDropsInstructions) => i,
            _ => None,
        };
        let ev = Ev::PreCompact {
            trigger: trigger.into(),
            custom_instructions: instr.unwrap_or_default().to_owned(),
        };
        let pre = state
            .lifecycle(cursor, cancel, &format!("{step}-pre"), ev)
            .await?;
        State::hook_context(ctx, &pre);
        if let Dec::Block(r) | Dec::Stop(r) = pre.decision {
            return Err(unsupported(&format!(
                "PreCompact hook blocked compaction: {r}"
            )));
        }
        let unfinished = ctx
            .pending_continuation
            .then(|| unfinished_server_turn_start(&msgs))
            .flatten();
        let mut retained = if ctx.pending_continuation {
            let start = unfinished
                .or_else(|| current_server_turn_start(&msgs))
                .or_else(|| msgs.iter().rposition(|m| m.role() == Role::Assistant))
                .unwrap_or(msgs.len());
            msgs.vec_mut().split_off(start)
        } else if matches!(mode, CM::Automatic)
            && let Some(s) = auto_compact_retain_start(&msgs)
        {
            if mutated(M::CompactionSummarizesRetained) {
                msgs[s..].to_vec()
            } else {
                msgs.vec_mut().split_off(s)
            }
        } else {
            Vec::new()
        };
        let ret_count = retained.len();
        let tools = cursor.template.tools.clone();
        let mut tpl = cursor.template.clone();
        let mut inline_low = false;
        if matches!(mode, CM::ContextRecovery) {
            tpl.effort_updates = false;
            let (thinking, low) = match recovery_thinking(&tpl.model) {
                RecoveryThinking::Disabled => (json!({"type":"disabled"}), false),
                RecoveryThinking::AdaptiveLow => (
                    json!({"type":"adaptive","block_binding":{"prefix_mismatch_behavior":"drop_block"}}),
                    true,
                ),
                RecoveryThinking::BetweenTools => (json!({"type":"between_tools"}), true),
            };
            tpl.thinking = Some(thinking);
            tpl.output_config = low.then_some(OutputConfig {
                effort: Some(Effort::Low),
                format: None,
            });
        } else if matches!(mode, CM::Automatic) {
            if mutated(M::CompactionDropsEffortUpdates) {
                tpl.effort_updates = false;
            }
            inline_low = tpl.effort_updates;
            if !inline_low
                && mutated(M::CompactionLowersTopLevelEffort)
                && let Some(cfg) = &mut tpl.output_config
            {
                cfg.effort = Some(Effort::Low);
            }
        }
        let prompt =
            instr.map(|t| format!("{COMPACTION_INSTRUCTIONS}\n\n## Compact Instructions\n{t}"));
        let parsed: Option<ModelSelection> = tpl.model.parse().ok();
        let can_server = !matches!(mode, CM::ContextRecovery)
            && !state.summary_refused.load(Ordering::SeqCst)
            && !state.holds_back_formats()
            && parsed.and_then(|m| m.as_claude()).is_some();
        let served = if can_server {
            let p = prompt.as_deref();
            state
                .summarized_by_server(ctx, &msgs, &tools, cancel, cursor, step, &tpl, p)
                .await?
        } else {
            None
        };
        if state.summary_refused.load(Ordering::SeqCst) {
            plain_summaries(&mut msgs);
            plain_summaries(&mut retained);
            plain_summaries(&mut ctx.messages);
        }
        let (response, kept, continued, summary) = if let Some((response, block)) = served {
            let summary = match &block {
                CB::Compaction { content, .. } => content.clone(),
                _ => String::new(),
            };
            let kept = server_compaction_history(block, retained, !manual, unfinished.is_some());
            (response, kept, String::new(), summary)
        } else {
            if matches!(mode, CM::ContextRecovery) || mutated(M::CompactionRewritesCachedMedia) {
                history::media_placeholders(&mut msgs);
            }
            if inline_low {
                msgs.push(Message::effort(Effort::Low).into());
            }
            msgs.push(user_text(
                prompt.as_deref().unwrap_or(COMPACTION_INSTRUCTIONS),
            ));
            let forced = format!("{step}-text");
            let mut response = None;
            let (mut no_think, mut no_bind) = (false, false);
            for (force_text, step) in [(false, step), (true, forced.as_str())] {
                let outcome = loop {
                    let scope = match (no_think, no_bind) {
                        (true, true) => Some("unsigned-thinking-no-thinking-binding"),
                        (true, false) => Some("unsigned-thinking"),
                        (false, true) => Some("no-thinking-binding"),
                        (false, false) => None,
                    };
                    let effect = cursor.effect(state, step);
                    let effect = match scope {
                        Some(s) => effect.map(|e| e.scoped(s)),
                        None => effect,
                    };
                    let rc = ResponseContext {
                        origin: cursor.host_context(state),
                        disable_tools: true,
                        force_text,
                        container: ctx.container.as_deref(),
                        previous_message_id: ctx.previous_message_id.as_deref(),
                        template: Some(&tpl),
                        wire_profile: cursor.wire_profile.as_ref(),
                        effect,
                        journal: None,
                        threaded: false,
                        preempt: None,
                        stamp: None,
                    };
                    match state
                        .response(&msgs, Some(tools.clone()), cancel, None, 0, rc)
                        .await
                    {
                        Err(f) if !no_think && unsigned_thinking(&f.error) => {
                            history::strip_thinking(&mut msgs);
                            let mut held = history::History::from(std::mem::take(&mut retained));
                            history::strip_thinking(&mut held);
                            retained = held.into_vec();
                            history::strip_thinking(&mut ctx.messages);
                            no_think = true;
                        }
                        Err(f)
                            if !no_bind
                                && refused_thinking_binding(&f.error)
                                && strip_thinking_binding(&mut tpl.thinking) =>
                        {
                            no_bind = true;
                        }
                        res => break res.map_err(|f| f.error)?,
                    }
                };
                if let Some(u) = outcome.upgrade {
                    ctx.recovery_notices.push(u.notice);
                }
                let msg = outcome.message;
                let done = !msg.content.iter().any(|b| matches!(b, CB::ToolUse { .. }));
                response = Some(msg);
                if done {
                    break;
                }
            }
            let response = response.ok_or_else(|| provider_error("compaction made no request"))?;
            if response.stop_reason != Some(StopReason::EndTurn) || response.role != Role::Assistant
            {
                return Err(provider_error("compaction summary did not end normally"));
            }
            let mut summary = String::new();
            for block in &response.content {
                match block {
                    CB::Text { text, .. } => summary.push_str(text),
                    CB::Thinking { .. } | CB::RedactedThinking { .. } => {}
                    _ => return Err(provider_error("compaction returned a tool block")),
                }
            }
            if summary.trim().is_empty() {
                return Err(provider_error("compaction returned empty summary"));
            }
            state.fact_compaction(op, retained.len(), &response).await?;
            let r = (!manual)
                .then(|| format!("\n{COMPACT_RESUME}"))
                .unwrap_or_default();
            let k = (!retained.is_empty())
                .then(|| format!("\n\n{COMPACT_KEPT}"))
                .unwrap_or_default();
            let (used, body) = (tools_used(&msgs), compact_summary(&summary));
            let continued =
                format!("{COMPACT_TOOLS_OPEN}{used}{COMPACT_TOOLS_CLOSE}\n{body}{r}{k}");
            (response, retained, continued, summary)
        };
        if cursor.tool_search {
            let refs = client_discovered_tools(&kept);
            state
                .discovered
                .update(|d| d.retain(|n| refs.contains(n.as_str())));
        }
        state.kept.set(None);
        state.kept_changed.notify_waiters();
        let replaced = std::mem::replace(&mut ctx.messages, kept.into());
        if state.archives_compacted() {
            let dropped = replaced.len().saturating_sub(ret_count);
            let old = replaced
                .into_iter()
                .take(dropped)
                .filter(|m| !summary_message(m));
            ctx.compacted.extend(old);
        } else {
            ctx.admitted_tool_ids = ctx.admitted_tool_ids.listed(&ctx.messages);
        }
        ctx.previous_message_id = Some(response.id.clone());
        ctx.summary = continued;
        ctx.recovery_notices.drain(..notices);
        ctx.rapid_compactions = match mode {
            CM::Automatic if ctx.rounds_since_compaction < 3 => {
                ctx.rapid_compactions.saturating_add(1)
            }
            CM::Automatic | CM::ContextRecovery => 1,
            CM::Manual(_) => 0,
        };
        ctx.rounds_since_compaction = 0;
        let packed = ctx.packed_messages();
        let c = ctx.container.as_deref();
        let extra = (c, ctx.rapid_compactions, state.course(ctx));
        state.fact_compacted(op, &response, &packed, extra).await?;
        ctx.auto_compaction_suppressed = true;
        let ev = Ev::PostCompact {
            trigger: trigger.into(),
            compact_summary: summary,
        };
        let mut outcome = state
            .lifecycle(cursor, cancel, &format!("{step}-post"), ev)
            .await;
        if let Ok(out) = &mut outcome
            && !out.additional_context.is_empty()
            && !mutated(M::PostCompactContextDropped)
        {
            let before = unfinished_server_turn_start(&ctx.messages).is_some()
                || mutated(M::PostCompactContextBeforeRetained);
            let at = before
                .then(|| usize::from(ctx.summary.is_empty()))
                .unwrap_or(ctx.messages.len());
            let added = out.additional_context.drain(..).map(user_text);
            ctx.messages.vec_mut().splice(at..at, added);
        }
        let sys = cursor.template.system.as_ref();
        ctx.active_context_tokens = packed_tokens(sys, &tools, &ctx.packed_messages());
        State::hook_context(ctx, &outcome?);
        Ok(response.usage)
    })
}

fn enqueue_steer(
    state: &State,
    turn: &mut TurnSteering,
    raw: String,
    prompt: Prompt,
    id: Option<String>,
    (index, after, durable): (u32, u32, bool),
) {
    if let Some(id) = &id {
        turn.receipts.insert(id.clone(), (raw, false));
    }
    let evs = &turn.events;
    let tid = evs.turn_id().unwrap_or(evs.request_id()).to_owned();
    let item = id
        .clone()
        .unwrap_or_else(|| nanocode_platform::uuid_v7().to_string());
    let ev = event::InputAccepted {
        session_id: &state.session_id,
        turn_id: &tid,
        item_id: format!("{tid}:steer:{item}"),
        kind: "steer",
        request_id: id.as_deref(),
        input: &prompt.instruction,
    };
    State::publish(evs, EK::InputAccepted, &ev);
    turn.pending.push_back(PendingSteer {
        prompt,
        message_id: id,
        index,
        after,
        boundary: None,
        durable,
    });
}

pub(super) fn carry_steers<'a>(
    state: &'a State,
    turn: &'a mut TurnSteering,
    policy: &'a dyn ClaudeExecutionPolicy,
    operation: &'a str,
    carried: &'a [(String, Prompt)],
) -> AgentFuture<'a, Result<()>> {
    Box::pin(async move {
        if carried.is_empty() {
            return Ok(());
        }
        let n = carried.len();
        let (mut frozen, mut steers) = (Vec::with_capacity(n), Vec::with_capacity(n));
        for (id, prompt) in carried {
            let raw = serde_json::to_string(prompt).map_err(provider_error)?;
            let p = crate::prompt::freeze(prompt.clone(), turn.images, &state.images).await?;
            let j = serde_json::to_string(&p).map_err(provider_error)?;
            steers.push((id.clone(), raw, j));
            frozen.push(p);
        }
        let accepted = policy
            .carry_steers(operation.to_owned(), steers.clone())
            .await?;
        assert_eq!(accepted.len(), n, "the store answers every carried steer");
        for (((id, raw, _), p), acc) in steers.into_iter().zip(frozen).zip(accepted) {
            if let Some((i, a)) = acc {
                turn.next_index = turn.next_index.max(i);
                enqueue_steer(state, turn, raw, p, Some(id), (i, a, true));
            }
        }
        Ok(())
    })
}

pub(super) fn accept_steer<'a>(
    state: &'a State,
    turn: &'a mut TurnSteering,
    id: Option<String>,
    prompt: Prompt,
) -> AgentFuture<'a, Result<bool>> {
    Box::pin(async move {
        if id.as_ref().is_some_and(String::is_empty) {
            return Err(inv_req("steer identity must not be empty"));
        }
        let raw = serde_json::to_string(&prompt).map_err(provider_error)?;
        if state.policy.is_none()
            && let Some(id) = &id
            && let Some((input, withdrawn)) = turn.receipts.get(id)
        {
            if input != &raw {
                return Err(inv_req(format!(
                    "steering message `{id}` already has different input"
                )));
            }
            if *withdrawn {
                return Err(inv_req(format!("steering message `{id}` was withdrawn")));
            }
            return Ok(false);
        }
        if !turn.accepting {
            return Err(NanocodeError::TurnNotSteerable);
        }
        let p = crate::prompt::freeze(prompt, turn.images, &state.images).await?;
        let (i, durable) = if let (Some(pol), Some(op)) = (&state.policy, &turn.operation)
            && pol.supports_steering()
        {
            let j = serde_json::to_string(&p).map_err(provider_error)?;
            let mci = turn.model_call_index;
            let Some(i) = pol
                .accept_steer(op.clone(), id.clone(), mci, raw.clone(), j)
                .await?
            else {
                return Ok(false);
            };
            (i, true)
        } else {
            if state.policy.is_some() && id.is_some() {
                return Err(inv_req(
                    "Claude execution policy does not support identified steering receipts",
                ));
            }
            let next = turn
                .next_index
                .checked_add(1)
                .ok_or_else(|| unsupported("Claude steer counter exhausted"))?;
            (next, false)
        };
        turn.next_index = i;
        let a = turn.model_call_index;
        enqueue_steer(state, turn, raw, p, id, (i, a, durable));
        turn.preempt.send_modify(|g| *g = g.wrapping_add(1));
        Ok(true)
    })
}
