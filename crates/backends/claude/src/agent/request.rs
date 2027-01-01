use super::{
    AgentEventKind as EK, ClaudeError as CE, ContentBlock as CB, ContentDelta as CD,
    HedgeOutcome as HO, HistoryMessage as HM, MessagesRequest as MReq, NanocodeError as NE,
    ResponseFailure as RF, ResponseOutcome as RO, ServerRecovery as SRec, StreamEvent as SE,
    telemetry::{AttemptTiming, CallPipeline, CallTiming, ModelCallTiming, elapsed_ns},
    *,
};
use crate::{
    FrozenWireProfile, MessageResponse as MR, PreparedWire, Speed, WireCache, WireProfile,
    WireStamp,
    openai_responses::is_openai_model,
    sim::{Mutation as M, mutated},
    transport::HttpError as HE,
};
use nanocode_agent_core::BackendError;
use nanocode_backend_claude_client::{MESSAGES_HEAD_TIMEOUT, MESSAGES_STREAM_IDLE_TIMEOUT};
use nanocode_platform::{elapsed, now, unix_millis};
use nanocode_trace::Span;
use nanocode_types::events::{ModelCallBilling, ModelCallCost};
use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    result::Result as StdResult,
};
fn add_ns(dst: &mut u64, t0: Instant) {
    *dst = dst.saturating_add(elapsed_ns(t0));
}
fn fail(error: NE, recovery: Option<SRec>) -> RF {
    RF { error, recovery }
}
fn cancelled(span: &Span, recovery: Option<SRec>) -> RF {
    telemetry::cancel_attempt(span);
    fail(NE::TurnCancelled, recovery)
}
struct CallCtx<'a> {
    st: &'a State,
    events: Option<&'a AgentEventPublisher>,
    idx: u32,
    started: Instant,
    tpl: Option<&'a MReq>,
}
impl CallCtx<'_> {
    #[inline(never)]
    fn complete(
        &self,
        res: &mut MR,
        mut timing: CallTiming,
        (attempt, thread, hedge, speed): (u32, Option<ThreadMode>, HO, Option<Speed>),
        tool_results: &[String],
    ) {
        self.st.price_response(self.tpl, &mut res.usage, hedge);
        let Some(events) = self.events else { return };
        let duration_ns = elapsed_ns(self.started);
        timing.total_ns = duration_ns;
        let first_event_ns = timing.first_event_ns.unwrap_or_default();
        let (first_output_ns, dispatch_ns) = (timing.first_output_ns, timing.preparation_ns);
        let mt = ModelCallTiming {
            attempt,
            first_event_ns,
            first_output_ns,
            dispatch_ns,
        };
        telemetry::record_model_response(&Span::current(), res, &mt);
        let u = &res.usage;
        let reported = u.cost.filter(|_| !mutated(M::ReportedCallPriceIgnored));
        let cost = match (reported, &u.estimated_cost) {
            (Some(a), _) => ModelCallCost::ReportedByProvider(a.nano_usd()),
            (None, Some(e)) => ModelCallCost::EstimatedFromUsage(e.amount().nano_usd()),
            (None, None) => ModelCallCost::Unpriced,
        };
        let input_tokens = u
            .input_tokens
            .saturating_add(u.cache_read_input_tokens)
            .saturating_add(u.cache_creation_input_tokens);
        let tool_calls = res
            .content
            .iter()
            .filter(|b| matches!(b, CB::ToolUse { .. }))
            .count();
        let reasoning = u.reasoning_output_tokens;
        let output_tokens_details = (reasoning > 0).then_some(event::OutputTokensDetails {
            reasoning_tokens: reasoning,
        });
        let billing = (!timing.replayed).then(|| ModelCallBilling {
            service_tier: ServiceTier::from_fast_mode(u.served_fast(speed)),
            cost,
        });
        let message_thread = thread.map(|m| event::MessageThread {
            mode: m.as_str(),
            create_reason: m.create_reason().map(CreateReason::as_str),
        });
        let usage = event::ModelCallUsage {
            input_tokens,
            input_tokens_details: event::InputTokensDetails {
                cached_tokens: u.cache_read_input_tokens,
                cache_write_tokens: u.cache_creation_input_tokens,
            },
            output_tokens: u.output_tokens,
            output_tokens_details,
            total_tokens: input_tokens.saturating_add(u.output_tokens),
        };
        let ev = event::ModelCallCompleted {
            call_index: self.idx.saturating_add(1),
            model: &res.model,
            response_id: &res.id,
            attempt,
            connection_generation: 0,
            status: res.stop_reason.unwrap_or(StopReason::Unknown),
            duration_ns,
            time_to_first_event_ns: first_event_ns,
            time_to_first_output_ns: first_output_ns,
            time_to_dispatch_ns: dispatch_ns,
            tool_calls,
            usage,
            billing,
            speed: if matches!(speed, Some(Speed::Fast)) {
                "fast"
            } else {
                "standard"
            },
            timing,
            message_thread,
            hedge,
            tool_results,
        };
        self.st.emit(events, EK::ModelCallCompleted, ev);
    }
    fn replay(
        &self,
        v: Value,
        sent: &[HM],
        upgrade: Option<durable::CodeOnlyUpgrade>,
    ) -> StdResult<RO, RF> {
        let mut message = serde_json::from_value(v).map_err(durable::recovery_error)?;
        let carried = intact_tool_results(sent);
        let timing = CallTiming {
            replayed: true,
            ..Default::default()
        };
        self.complete(
            &mut message,
            timing,
            (0, None, HO::Unneeded, None),
            &carried,
        );
        Ok(RO {
            message,
            record: None,
            upgrade,
            replayed: true,
            duration_ns: None,
            attempt: None,
            time_to_first_event_ns: None,
            time_to_first_output_ns: None,
        })
    }
}
#[derive(Default)]
struct StreamState {
    pipeline: CallPipeline,
    first_event: Option<u64>,
    first_output: Option<u64>,
    completed_ns: Option<u64>,
    message_id: Option<String>,
    thinking_item: Option<(usize, String)>,
    tool_blocks: HashMap<usize, (String, String)>,
    acc: Option<MessageAccumulator>,
}
impl StreamState {
    #[inline(never)]
    fn process(
        &mut self,
        ctx: &CallCtx<'_>,
        next: Option<StdResult<SE, CE>>,
        recovery: &mut Option<SRec>,
        shown: &mut Option<String>,
    ) -> Option<StdResult<MR, CE>> {
        let event = match next {
            Some(Ok(e)) => e,
            Some(Err(e)) => return Some(Err(e)),
            None => return Some(Err(CE::IncompleteStream)),
        };
        let p = &mut self.pipeline;
        p.event_count = p.event_count.saturating_add(1);
        self.first_event
            .get_or_insert_with(|| elapsed_ns(ctx.started));
        if let Some(r) = recovery.as_mut() {
            r.observe(&event);
        }
        if let SE::MessageStart { message } = &event {
            self.message_id = Some(shown.get_or_insert_with(|| message.id.clone()).clone());
        }
        if let SE::ContentBlockStart {
            index: b,
            content_block: CB::ToolUse { id, name, .. },
        } = &event
            && ctx.st.tool_input_deltas
        {
            self.tool_blocks.insert(*b, (id.clone(), name.clone()));
        }
        let delta = match &event {
            SE::ContentBlockStart {
                index: b,
                content_block: CB::Thinking { thinking: t, .. },
            }
            | SE::ContentBlockDelta {
                index: b,
                delta: CD::ThinkingDelta { thinking: t },
            } if !t.is_empty() => Some((EK::ReasoningSummaryDelta, *b, t)),
            SE::ContentBlockDelta {
                index: b,
                delta: CD::TextDelta { text: t },
            } if !t.is_empty() => Some((EK::AssistantDelta, *b, t)),
            SE::ContentBlockDelta {
                index: b,
                delta: CD::InputJsonDelta { partial_json: t },
            } if !t.is_empty() && self.tool_blocks.contains_key(b) => {
                Some((EK::ToolInputDelta, *b, t))
            }
            _ => None,
        };
        if let Some((kind, block, text)) = delta {
            let model_elapsed_ns = elapsed_ns(ctx.started);
            self.first_output.get_or_insert(model_elapsed_ns);
            if let Some(events) = ctx.events {
                if kind == EK::ReasoningSummaryDelta
                    && let Some(id) = self.message_id.as_ref()
                    && self.thinking_item.as_ref().is_none_or(|(c, _)| *c != block)
                {
                    self.thinking_item = Some((block, format!("{id}:thinking:{block}")));
                }
                let tool = (kind == EK::ToolInputDelta)
                    .then(|| self.tool_blocks.get(&block))
                    .flatten();
                let item_id = match (kind, self.thinking_item.as_ref()) {
                    (EK::ToolInputDelta, _) => None,
                    (EK::ReasoningSummaryDelta, Some((_, item))) => Some(item.as_str()),
                    _ => self.message_id.as_deref(),
                };
                let t0 = now();
                let d = TextDeltaRef {
                    model_call_index: ctx.idx.saturating_add(1),
                    item_id: item_id.map(Cow::Borrowed),
                    call_id: tool.map(|(id, _)| Cow::Borrowed(id.as_str())),
                    tool: tool.map(|(_, n)| Cow::Borrowed(n.as_str())),
                    phase: None,
                    text: Cow::Borrowed(text),
                    model_elapsed_ns: Some(model_elapsed_ns),
                };
                let _ = events.emit_text_delta(kind, d, None);
                add_ns(&mut p.display_delta_emit_ns, t0);
                p.display_delta_count = p.display_delta_count.saturating_add(1);
                let bytes = u64::try_from(text.len()).unwrap_or(u64::MAX);
                p.display_delta_bytes = p.display_delta_bytes.saturating_add(bytes);
            }
        }
        let pushed = match self.acc.as_mut() {
            Some(acc) => acc.push(event),
            None => MessageAccumulator::new(event).map(|s| {
                self.acc = Some(s);
                false
            }),
        };
        match pushed {
            Err(e) => Some(Err(e)),
            Ok(true) => {
                self.completed_ns = Some(elapsed_ns(ctx.started));
                let t0 = now();
                let res = self
                    .acc
                    .take()
                    .map_or(Err(CE::IncompleteStream), MessageAccumulator::finish);
                p.collect_ns = elapsed_ns(t0);
                Some(res)
            }
            Ok(false) => None,
        }
    }
}
pub(super) fn request_response<'a>(
    state: &'a State,
    messages: &'a [HM],
    tools: Option<Vec<ClaudeToolSpec>>,
    cancel: &'a Cancellation,
    events: Option<&'a AgentEventPublisher>,
    index: u32,
    context: ResponseContext<'a>,
) -> AgentFuture<'a, StdResult<RO, RF>> {
    Box::pin(request_response_inner(
        state, messages, tools, cancel, events, index, context,
    ))
}
async fn request_response_inner(
    state: &State,
    messages: &[HM],
    tools: Option<Vec<ClaudeToolSpec>>,
    cancel: &Cancellation,
    events: Option<&AgentEventPublisher>,
    index: u32,
    context: ResponseContext<'_>,
) -> StdResult<RO, RF> {
    let ctx = CallCtx {
        st: state,
        events,
        idx: index,
        started: now(),
        tpl: context.template,
    };
    let cache_key = if mutated(M::OpenAiForkChangesCacheKey) || state.conversation_id.is_empty() {
        state.session_id.as_str()
    } else {
        state.conversation_id.as_str()
    };
    let client = state
        .client
        .restore_wire_profile(context.wire_profile)
        .for_session(&state.session_id)
        .with_prompt_cache_key(cache_key);
    let mut request = context
        .template
        .cloned()
        .unwrap_or_else(|| state.request_template(state.speed(), EffortPin::Unpinned));
    if let Some(tools) = tools {
        request.tools = tools;
    }
    let has_srv = request
        .tools
        .iter()
        .any(|t| matches!(t, ClaudeToolSpec::Server(_)));
    let mut recovery = (!context.disable_tools && has_srv).then(SRec::default);
    let mut suffix: Vec<HM> = Vec::new();
    request.container = context.container.map(str::to_owned);
    if request.diagnostics.is_some() {
        request.diagnostics = Some(json!({"previous_message_id": context.previous_message_id}));
    }
    request.tool_choice = context.force_text.then(|| json!({"type": "none"}));
    let cleared = state
        .wire_cleared(
            messages,
            context.stamp,
            &suffix,
            request.effort_updates,
            request.cache_control.as_ref(),
        )
        .await?;
    images::hydrate_blob_sizes(&state.images, &cleared.sent, &state.blob_sizes).await?;
    let profile = context
        .wire_profile
        .map_or_else(|| client.wire_profile(), FrozenWireProfile::view);
    let render = state.render(&request.model, profile);
    let (mut sent, mut wire, mut imaged) = render.wire(&mut request, cleared, true)?;
    state.sync_wire_lineage(&sent);
    telemetry::record_prompt(
        &Span::current(),
        &request,
        &sent,
        client.uses_subscription(),
        &state.wire_cache,
    );
    if cancel.is_cancelled() && context.effect.is_none() {
        return Err(NE::TurnCancelled.into());
    }
    let needs_upgrade = state.code_only && !durable::is_code_only_catalog(&request.tools);
    let (mut journal, mut preempt) = (context.journal, context.preempt);
    let admitted = match &context.effect {
        Some(effect) => {
            let writes = journal
                .as_deref_mut()
                .map(Journal::take)
                .unwrap_or_default();
            let adv = writes
                .iter()
                .any(|w| matches!(w, crate::execution::JournalWrite::Advance(_)));
            let admitted = effect.begin_model(&wire, writes).await?;
            if adv {
                state.persistence_ready.notify_waiters();
            }
            admitted
        }
        None => Step::Execute,
    };
    let upgrade = match admitted {
        Step::Interrupted => {
            return Err(durable::recovery_error(
                "model step was admitted with an interrupted tool outcome",
            )
            .into());
        }
        Step::Replay(v) if v.get("refused").is_some() => {
            let msg = v["refused"].as_str().unwrap_or_default().to_owned();
            return Err(NE::Response(BackendError(Box::new(CE::Protocol(msg)))).into());
        }
        Step::Replay(v) if v.get("code_only_tools").is_some() => Some(
            serde_json::from_value::<durable::CodeOnlyUpgrade>(v)
                .map_err(durable::recovery_error)?,
        ),
        Step::Replay(v) => return ctx.replay(v, &sent, None),
        Step::Execute if needs_upgrade => {
            let up = durable::CodeOnlyUpgrade::new(state.code_only_tools(), context.disable_tools);
            if let Some(e) = &context.effect {
                e.complete(serde_json::to_value(&up).map_err(provider_error)?)
                    .await?;
            }
            Some(up)
        }
        Step::Execute => None,
    };
    let rep_eff = upgrade
        .as_ref()
        .and_then(|_| context.effect.as_ref().map(|e| e.scoped("code-only")));
    let active_effect = rep_eff.as_ref().or(context.effect.as_ref());
    if let Some(up) = &upgrade {
        request.tools = up.code_only_tools.clone();
        suffix.push(Message::text(Role::User, &up.notice).into());
        let cleared = state
            .wire_cleared(
                messages,
                None,
                &suffix,
                request.effort_updates,
                request.cache_control.as_ref(),
            )
            .await?;
        (sent, wire, imaged) = render.wire(&mut request, cleared, false)?;
        state.sync_wire_lineage(&sent);
        recovery = Some(SRec {
            retirement_notice: Some(up.notice.clone()),
            ..Default::default()
        });
        if let Some(e) = &rep_eff
            && let Step::Replay(v) = e.begin_model(&wire, Vec::new()).await?
        {
            return ctx.replay(v, &sent, Some(up.clone()));
        }
    }
    let inlined = if imaged {
        images::inline_images(&state.images, &sent).await?
    } else {
        None
    };
    if let Some(inl) = &inlined {
        wire = render.body_fresh(&request, inl)?;
    }
    if crate::sim::request_bodies_verified() {
        let out = inlined.as_deref().unwrap_or(&sent);
        let a = render
            .body_fresh(&request, out)?
            .resolved()
            .await
            .map_err(provider_error)?;
        let w = wire.resolved().await.map_err(provider_error)?;
        if w.body() != a.body() {
            return Err(
                provider_error("a planned request body differs from the assembled bytes").into(),
            );
        }
        let wd = w.durable_input().map_err(provider_error)?;
        let ad = a.durable_input().map_err(provider_error)?;
        if wd.get() != ad.get() {
            return Err(provider_error(
                "a planned request body durable input differs from the assembled input",
            )
            .into());
        }
        if w.wire_digests() != a.wire_digests() {
            return Err(provider_error(
                "a planned request body digests differ from the assembled digests",
            )
            .into());
        }
    }
    if mutated(M::BufferRequestBody) {
        wire = wire.resolved().await.map_err(provider_error)?;
    }
    let (request, sent) = (Arc::new(request), Arc::new(sent));
    state.recycle_wire(&sent);
    let outgoing = inlined.as_deref().unwrap_or(&sent);
    let thread = state.message_thread.as_ref().filter(|_| {
        context.threaded && !client.uses_subscription() && !is_openai_model(&request.model)
    });
    let max_attempts = if context.disable_tools { 3 } else { 11 };
    let (mut attempt, mut waited, mut stalled) = (0_u32, Duration::ZERO, false);
    let (mut dispatched, mut shown): (Option<u64>, Option<String>) = (None, None);
    loop {
        if cancel.is_cancelled() {
            return Err(fail(
                NE::TurnCancelled,
                upgrade.is_some().then_some(recovery).flatten(),
            ));
        }
        attempt += 1;
        let span = telemetry::attempt_span(index.saturating_add(1), attempt, max_attempts);
        let (attempt_started, attempt_started_ns) = (now(), elapsed_ns(ctx.started));
        let (mut accepted, mut response_headers_ns, mut send_ns) = (false, None, None);
        let mut ss = StreamState::default();
        let turn = match thread {
            Some(t) => {
                let turn = t
                    .read(|t| t.plan(&request, outgoing, now()))
                    .map_err(provider_error)?;
                let loaded = match turn.mode() {
                    ThreadMode::Continue => state.load_stored(turn.new_messages(outgoing)).await?,
                    _ => Vec::new(),
                };
                let attached = client.attach_thread(
                    &mut wire,
                    &request,
                    outgoing,
                    &turn,
                    Some(&state.wire_cache),
                );
                State::unload_stored(loaded);
                attached.map_err(provider_error)?;
                if let ThreadMode::Create(r) = turn.mode() {
                    nanocode_trace::debug!(
                        target: "nanocode_claude",
                        session_id = %state.session_id,
                        model_call_index = index.saturating_add(1),
                        reason = r.as_str(),
                        "Claude sends the whole conversation to create a message thread"
                    );
                }
                Some(turn)
            }
            None => None,
        };
        dispatched.get_or_insert_with(|| elapsed_ns(ctx.started));
        let parked = active_effect
            .filter(|_| state.parking.enabled() && matches!(state.lineage.origin, Origin::Subagent))
            .and_then(|e| {
                let req = wire.durable_input().ok()?;
                let (op, step) = e.key();
                let key = parked::Key {
                    operation: op.into(),
                    step: step.into(),
                    request: req.get().into(),
                };
                state.parking.enter(key, |k| {
                    parked::ModelCall::start(client.clone(), wire.clone(), k, span.clone())
                })
            });
        let hedging = state.hedging.as_deref().filter(|_| turn.is_none());
        let opening = async {
            match (&parked, hedging) {
                (Some((c, _)), _) => (HO::Unneeded, c.opened().await.map(|()| c.stream())),
                (None, Some(h)) => {
                    let permit = client.admit().await;
                    let r = h
                        .race_when(
                            &request.model,
                            client.stream_admitted(&wire, permit),
                            || client.try_admit().map(|p| client.stream_hedge(&wire, p)),
                        )
                        .await;
                    (r.outcome, r.result)
                }
                (None, None) => (HO::Unneeded, client.stream_prepared(&wire).await),
            }
        };
        let (hedge, opened) = nanocode_sync::select! {
            () = cancel.cancelled() => return Err(cancelled(&span, recovery)),
            () = steered(preempt.as_deref_mut().filter(|_| preemptible(recovery.as_ref()))) => {
                return Err(cancelled(&span, None));
            }
            result = opening.instrument(span.clone()) => result,
        };
        telemetry::record_hedge(&span, hedge);
        let mut keep_reach = None;
        if opened.is_ok() {
            response_headers_ns = Some(elapsed_ns(ctx.started));
            let reach = elapsed(attempt_started);
            send_ns = Some(u64::try_from(reach.as_nanos()).unwrap_or(u64::MAX));
            keep_reach = Some(reach);
            state.kept.set(None);
            state.requested.set(Some(attempt_started));
            state
                .requested_at
                .store(unix_millis() / 1000, Ordering::SeqCst);
        }
        let result = match opened {
            Err(error) => Err(error),
            Ok(mut stream) => {
                accepted = true;
                let mut cancel_fut = std::pin::pin!(cancel.cancelled());
                loop {
                    let t0 = now();
                    let idle = if ss.first_output.is_some() {
                        MESSAGES_STREAM_IDLE_TIMEOUT
                    } else {
                        MESSAGES_HEAD_TIMEOUT
                    };
                    let mut next = nanocode_sync::select! {
                        () = &mut cancel_fut => return Err(cancelled(&span, recovery)),
                        () = steered(preempt.as_deref_mut().filter(|_| preemptible(recovery.as_ref()))) => {
                            return Err(cancelled(&span, None));
                        }
                        () = sleep(idle) => break Err(CE::Transport(HE::Transport {
                            detail: format!("Messages stream stalled without progress for {}s", idle.as_secs()),
                            retryable: true,
                            timeout: true,
                            unsent: false,
                        })),
                        event = stream.next().instrument(span.clone()) => event,
                    };
                    add_ns(&mut ss.pipeline.receive_decode_ns, t0);
                    let ended = loop {
                        if let Some(done) = ss.process(&ctx, next, &mut recovery, &mut shown) {
                            break Some(done);
                        }
                        let t0 = now();
                        let ready = stream.next().now_or_never();
                        add_ns(&mut ss.pipeline.receive_decode_ns, t0);
                        match ready {
                            Some(ready) => next = ready,
                            None => break None,
                        }
                    };
                    if let Some(ev) = events {
                        let t0 = now();
                        let _ = ev.flush_deltas();
                        add_ns(&mut ss.pipeline.display_delta_emit_ns, t0);
                    }
                    if let Some(ended) = ended {
                        break ended;
                    }
                }
            }
        };
        if let Some((_, parked)) = parked
            && !parked.leave()
        {
            cancel.cancelled().await;
            return Err(cancelled(&span, recovery));
        }
        let at = AttemptTiming {
            accepted,
            first_event_ns: ss.first_event,
            first_output_ns: ss.first_output,
            duration_ns: elapsed_ns(attempt_started),
        };
        telemetry::record_attempt(&span, &at);
        let error = match result {
            Ok(mut response) => {
                telemetry::complete_attempt(&span);
                if let Some(reach) = keep_reach
                    && events.is_some()
                    && request.cache_control.is_some()
                    && !is_openai_model(&request.model)
                    && turn.is_none()
                {
                    state.keep(keep::KeptRequest {
                        request: Arc::clone(&request),
                        sent: Arc::clone(&sent),
                        wire_profile: context.wire_profile.cloned(),
                        origin: context.origin.clone(),
                        reach,
                    });
                }
                let blank = |b: &CB| matches!(b, CB::Text { text, .. } if text.trim().is_empty());
                if !response.content.iter().all(blank) {
                    response.content.retain(|b| !blank(b));
                }
                if state.upstream_context {
                    upstream_tool_defaults(&mut response.content);
                }
                if let (Some(t), Some(turn)) = (thread, &turn) {
                    let at = now();
                    t.modify(|t| t.complete(turn, &response, at))
                        .map_err(provider_error)?;
                }
                if let Some(id) = shown.take() {
                    response.id = id;
                }
                state
                    .client
                    .clone()
                    .for_session(&state.session_id)
                    .clear_root_region();
                let mut record = None;
                if let Some(effect) = active_effect
                    && !effect.hold(&response)
                {
                    let (comp, owner) =
                        effect.model_completion(&mut response, state.pages_messages())?;
                    record = owner;
                    match journal.as_deref_mut() {
                        Some(j) => j.complete(comp),
                        None => state.policy_writes(effect, vec![comp]).await?,
                    }
                }
                let timing = CallTiming {
                    replayed: false,
                    preparation_ns: dispatched,
                    attempt_started_ns: Some(attempt_started_ns),
                    send_ns,
                    response_headers_ns,
                    first_event_ns: ss.first_event,
                    first_output_ns: ss.first_output,
                    response_completed_ns: ss.completed_ns,
                    total_ns: 0,
                    pipeline: Some(ss.pipeline),
                };
                let meta = (
                    attempt,
                    turn.as_ref().map(ThreadTurn::mode),
                    hedge,
                    request.speed,
                );
                let intact = intact_tool_results(outgoing);
                ctx.complete(&mut response, timing, meta, &intact);
                return Ok(RO {
                    message: response,
                    record,
                    upgrade,
                    replayed: false,
                    duration_ns: Some(elapsed_ns(ctx.started)),
                    attempt: Some(attempt),
                    time_to_first_event_ns: ss.first_event,
                    time_to_first_output_ns: ss.first_output,
                });
            }
            Err(error) => error,
        };
        if matches!(&error, CE::Transport(HE::Interrupted { .. })) {
            telemetry::fail_attempt(&span, &error, None, false);
            return Err(fail(NE::TurnStopped, None));
        }
        if let (Some(t), Some(turn)) = (thread, &turn)
            && t.update(|t| t.recover(turn, &error)) == ThreadRecovery::Resend
        {
            telemetry::fail_attempt(&span, &error, Some(0), false);
            nanocode_trace::debug!(
                target: "nanocode_claude",
                session_id = %state.session_id,
                model_call_index = index.saturating_add(1),
                %error,
                "Claude could not use the conversation's message thread; sending the request again"
            );
            attempt -= 1;
            continue;
        }
        let patient = !accepted
            && !context.disable_tools
            && matches!(&error, CE::Http { status, body, .. } if retry::patient_status_with_body(*status, body));
        let uncertain = !patient
            && (accepted
                || matches!(&error, CE::Transport(e) if !e.is_unsent())
                || matches!(&error, CE::StreamError { .. } | CE::IncompleteStream)
                || matches!(&error, CE::Http { status, .. } if *status >= 500));
        let retry_after = match &error {
            CE::Http { retry_after, .. } => *retry_after,
            _ => None,
        };
        let jitter =
            100 + (u64::from(index) * 31 + u64::from(attempt) * 17) % (RETRY_JITTER_PERCENT + 1);
        let cap = RETRY_BASE_MS
            .saturating_mul(2_u64.saturating_pow(attempt - 1))
            .min(RETRY_CAP_MS);
        let backoff = Duration::from_millis(cap * jitter / 100);
        let base_delay = retry_after.map_or(backoff, |d| d.max(backoff));
        let throttled = error.is_throttled() && !context.disable_tools;
        let attempts = if throttled {
            THROTTLED_ATTEMPTS
        } else {
            max_attempts
        };
        let stall = accepted
            && (matches!(
                &error,
                CE::Transport(HE::Transport {
                    timeout: true,
                    unsent: false,
                    ..
                })
            ) || (ss.first_output.is_none() && matches!(&error, CE::IncompleteStream)));
        let stalled_again = stall && stalled;
        stalled |= stall;
        let delay = if patient {
            retry::patient_delay(base_delay, waited, attempts.saturating_sub(attempt))
        } else {
            base_delay
        };
        let exhausted = if patient {
            attempt >= attempts || waited + delay > retry::PATIENCE
        } else {
            attempt >= attempts
                || delay > Duration::from_secs(60)
                || (throttled && waited + delay > THROTTLED_WAIT)
                || stalled_again
        };
        if exhausted || !error.is_transient() || (uncertain && recovery.is_some()) {
            telemetry::fail_attempt(&span, &error, None, retry_after.is_some());
            let error = match error {
                CE::Transport(HE::Transport { detail, unsent, .. }) if stalled_again => {
                    CE::Transport(HE::Transport {
                        detail: format!("{detail}, twice in a row"),
                        retryable: false,
                        timeout: false,
                        unsent,
                    })
                }
                e => e,
            };
            let error = NE::Response(BackendError(Box::new(error)));
            let refusable = unsigned_thinking(&error)
                || refused_thinking_binding(&error)
                || request_too_large(&error)
                || refused_pdf(&error)
                || (refused_summary(&error)
                    && (request.compaction.is_some() || error.to_string().contains("compaction")))
                || (refused_tool_changes(&error)
                    && sent
                        .iter()
                        .any(|m| m.mentions("tool_") && m.any_block(tool_change)));
            if refusable && let Some(effect) = active_effect {
                effect.refuse(&error).await?;
            }
            return Err(fail(
                error,
                (uncertain || upgrade.is_some())
                    .then_some(recovery)
                    .flatten(),
            ));
        }
        let delay_ns = u64::try_from(delay.as_nanos()).unwrap_or(u64::MAX);
        telemetry::fail_attempt(&span, &error, Some(delay_ns), retry_after.is_some());
        drop(span);
        if let Some(ev) = events {
            state.emit(
                ev,
                EK::ModelAttemptRetrying,
                json!({
                    "model_call_index": index.saturating_add(1),
                    "error_class": telemetry::retry_class(&error),
                    "attempt": attempt,
                    "next_attempt": attempt + 1,
                    "max_attempts": attempts,
                    "delay_ns": delay_ns,
                    "server_requested_delay": retry_after.is_some(),
                    "throttled": throttled,
                    "error": error.to_string(),
                }),
            );
        }
        waited += delay;
        nanocode_sync::select! {
            () = cancel.cancelled() => {}
            () = sleep(delay) => {}
        }
    }
}
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingRetention {
    #[default]
    Session,
    Turn,
}
#[doc(hidden)]
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RenderPolicy {
    pub(crate) model: String,
    pub(super) context_window_tokens: u64,
    pub(super) omit_custom_model_thinking: bool,
    pub(super) thinking: ThinkingRetention,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) total_tokens_reminder: bool,
}
impl RenderPolicy {
    pub(super) fn prepared(&self, mut messages: history::History) -> history::History {
        if self.thinking == ThinkingRetention::Turn {
            history::strip_closed_thinking(&mut messages);
        }
        if self.omit_custom_model_thinking
            && self
                .model
                .parse::<nanocode_agent_core::ClaudeModel>()
                .is_err()
            && !is_openai_model(&self.model)
        {
            history::strip_thinking(&mut messages);
        }
        messages
    }
    pub(super) fn render<'a>(&self, cache: &'a WireCache, profile: WireProfile<'a>) -> Render<'a> {
        Render {
            images: request_images(&self.model, self.context_window_tokens),
            cache,
            profile,
            blob_sizes: None,
        }
    }
}
pub(crate) fn rendered_body(
    policy: &RenderPolicy,
    profile: &FrozenWireProfile,
    request: MReq,
    messages: Vec<Message>,
) -> Result<String> {
    rendered_wire(policy, profile, request, messages).map(|w| w.body().to_owned())
}
pub(crate) fn rendered_wire(
    policy: &RenderPolicy,
    profile: &FrozenWireProfile,
    mut request: MReq,
    messages: Vec<Message>,
) -> Result<PreparedWire> {
    let msgs: Vec<_> = messages.into_iter().map(HM::from).collect();
    let cache = WireCache::default();
    let cleared = policy.prepared(history::History::from(wire_messages(
        &msgs,
        &[],
        request.effort_updates,
    )));
    let r = policy.render(&cache, profile.view());
    Ok(
        r.wire(&mut request, WireScratch::from_history(cleared), true)?
            .1,
    )
}
pub(super) struct Render<'a> {
    images: ImageWindow,
    cache: &'a WireCache,
    profile: WireProfile<'a>,
    blob_sizes: Option<&'a Atom<HashMap<String, usize>>>,
}
impl State {
    pub(super) fn render<'a>(&'a self, model: &str, profile: WireProfile<'a>) -> Render<'a> {
        Render {
            images: request_images(model, self.context_window_tokens),
            cache: &self.wire_cache,
            profile,
            blob_sizes: Some(&self.blob_sizes),
        }
    }
}
impl Render<'_> {
    pub(super) fn wire(
        &self,
        request: &mut MReq,
        mut cleared: WireScratch,
        prefix: bool,
    ) -> Result<(WireScratch, PreparedWire, bool)> {
        let openai = is_openai_model(&request.model);
        let sub = self.profile.uses_subscription() && !openai;
        let sizes = self.blob_sizes.map(|s| s.read(Clone::clone));
        let (sent, kept, total, evicted) = images::evict_images_cached_with(
            self.images,
            cleared.sent,
            Some(self.cache),
            sizes.as_ref(),
        );
        cleared.sent = sent;
        if evicted > 0 {
            cleared.mark_dirty();
        }
        if openai {
            let wire = self.body(request, &cleared.sent, Some(cleared.sent.wire_stamp()))?;
            return Ok((cleared, wire, total > 0));
        }
        if cleared.released_system {
            request.release_system_marker_for(sub);
        }
        let layout = |s: &history::History| self.cache.layout_stamped(s, Some(s.wire_stamp()));
        if kept.iter().any(Option::is_some) {
            let l = layout(&cleared.sent);
            let sys0 = request.system.as_ref().map(Arc::as_ptr);
            let (fe, first, marked) = (
                Cell::new(false),
                Cell::new(usize::MAX),
                RefCell::new(Vec::new()),
            );
            cleared
                .sent
                .edit_in_place_tracked(|msgs, changed| {
                    let base = msgs.as_ptr() as usize;
                    let res =
                        request.cache_floors_editing(l, msgs, kept, sub, |msg: &mut HM, edit| {
                            fe.set(true);
                            let idx = (std::ptr::from_ref(msg) as usize - base)
                                / std::mem::size_of::<HM>();
                            first.set(first.get().min(idx));
                            let mut ed = msg.make_mut();
                            let before: Vec<_> =
                                ed.content.iter().map(CB::has_cache_control).collect();
                            let res = edit(&mut ed);
                            if res.is_ok() {
                                for (bi, b) in ed.content.iter().enumerate() {
                                    if b.has_cache_control()
                                        && !before.get(bi).copied().unwrap_or(false)
                                    {
                                        marked.borrow_mut().push((idx, bi));
                                    }
                                }
                            }
                            res
                        });
                    *changed = fe.get();
                    (res, first.get())
                })
                .map_err(provider_error)?;
            if fe.get() {
                let rel = request.system.as_ref().map(Arc::as_ptr) != sys0;
                cleared.record_floor_edit(
                    request.cache_control.as_ref(),
                    rel,
                    true,
                    first.get(),
                    marked.into_inner(),
                );
            }
        }
        if prefix {
            request
                .cache_prefix_with(layout(&cleared.sent), sub)
                .map_err(provider_error)?;
        }
        let wire = self.body(request, &cleared.sent, Some(cleared.sent.wire_stamp()))?;
        Ok((cleared, wire, total > 0))
    }
    pub(super) fn body(
        &self,
        req: &MReq,
        sent: &[HM],
        stamp: Option<WireStamp>,
    ) -> Result<PreparedWire> {
        self.profile
            .prepare_cached_wire_stamped(req, sent, true, Some(self.cache), stamp)
            .map_err(provider_error)
    }
    pub(super) fn body_fresh(&self, req: &MReq, sent: &[HM]) -> Result<PreparedWire> {
        let fresh = self.cache.fresh_empty();
        self.profile
            .prepare_cached_wire_stamped(req, sent, true, Some(&fresh), None)
            .map_err(provider_error)
    }
}
fn intact_tool_results(messages: &[HM]) -> Vec<String> {
    let mut ids = Vec::new();
    for msg in messages.iter().rev() {
        if msg.role() == Role::Assistant {
            break;
        }
        if msg.role() != Role::User || msg.is_cleared() {
            continue;
        }
        if let Some(intact) = msg.intact_results() {
            ids.extend(intact);
            continue;
        }
        for block in &msg.view().content {
            if let CB::ToolResult {
                tool_use_id,
                content,
                is_error,
                ..
            } = block
                && *is_error != Some(true)
                && !match content {
                    ToolResultContent::Text(t) => t == clearing::CLEARED,
                    ToolResultContent::Blocks(b) => {
                        b.len() == 1 && b[0]["text"].as_str() == Some(clearing::CLEARED)
                    }
                }
            {
                ids.push(tool_use_id.clone());
            }
        }
    }
    ids
}
