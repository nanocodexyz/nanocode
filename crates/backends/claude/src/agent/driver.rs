use super::*;
use crate::prompt::{ImageResolution, freeze, freeze_admitted};
use crate::sim::{Mutation, mutated};
use crate::{ClaudeLifecycleEvent, ClaudeLifecycleInvocation};
use nanocode_agent_core::ExecutionPolicyDisposition;
use serde_json::json;
use std::convert::identity;

async fn wait_idle(s: &State, mut done: impl FnMut() -> bool) {
    loop {
        let mut n = std::pin::pin!(s.idle.notified());
        n.as_mut().enable();
        if done() {
            return;
        }
        n.await;
    }
}
fn map_rec(e: NanocodeError) -> NanocodeError {
    match e.execution_policy_disposition() {
        Some(ExecutionPolicyDisposition::Retry) => durable::recovery_error(e),
        _ => e,
    }
}
fn has_disp<T>(r: &Result<T>) -> bool {
    r.as_ref()
        .err()
        .is_some_and(|e| e.execution_policy_disposition().is_some())
}
async fn snap_json(s: &State, ctx: &Conversation) -> Result<Value> {
    serde_json::to_value(s.snapshot(ctx).await?).map_err(provider_error)
}
fn replay_term(
    s: &State,
    ev: &AgentEventPublisher,
    id: String,
    r: Result<TurnResult>,
) -> AdmittedTurn {
    s.accepted_turns.fetch_add(1, Ordering::SeqCst);
    let (status, kind) = match &r {
        Ok(_) => ("completed", AgentEventKind::RunCompleted),
        Err(NanocodeError::TurnCancelled) => ("cancelled", AgentEventKind::RunFailed),
        Err(_) => ("failed", AgentEventKind::RunFailed),
    };
    let mut pl = json!({
        "status": status, "model": s.model(), "effort": s.thinking().as_str(),
        "transport": "messages_sse", "orchestration": "claude", "replayed": true,
        "model_calls": 0, "tool_calls": 0, "duration_ms": 0, "duration_ns": 0,
        "final_message": r.as_ref().ok().map(TurnResult::final_message),
        "usage": r.as_ref().ok().and_then(TurnResult::usage),
        "error": r.as_ref().err().map(ToString::to_string),
        "estimated_cost": null, "cost_usd": null, "cost_status": "other"
    });
    if let Err(e) = &r {
        pl["failure"] = json!(run_failure(e));
    }
    s.emit(ev, kind, pl);
    AdmittedTurn {
        request_id: Some(id),
        result: TurnSettled::Ready(r),
    }
}
pub(super) fn compact(this: &Driver, inst: Option<String>) -> BackendFuture<Result<()>> {
    let s = this.state.clone();
    Box::pin(async move {
        let (tx, rx) = oneshot::channel();
        spawn_task(Box::pin(async move {
            let c = Arc::new(Cancellation::default());
            let (a, c2) = (Arc::clone(&s), c.clone());
            let r = s
                .session()
                .admit(move || Box::pin(compact_held(a, c2, inst)))
                .await;
            let res = r.and_then(identity);
            s.compaction_cancel.update(|reg| {
                if reg.as_ref().is_some_and(|t| Arc::ptr_eq(t, &c)) {
                    *reg = None;
                }
            });
            if has_disp(&res) {
                s.life.stop();
            }
            let _ = tx.send(res);
        }));
        rx.await.unwrap_or(Err(NanocodeError::TurnStopped))
    })
}
async fn compact_held(s: Arc<State>, c: Arc<Cancellation>, inst: Option<String>) -> Result<()> {
    if s.life.stopped() {
        return Err(NanocodeError::AgentStopped);
    }
    if let Some(f) = s.facts().filter(|f| f.facts_only())
        && !mutated(Mutation::CompactionWithoutTemplate)
        && f.read(|fold| fold.rendering().is_none()).await?
    {
        let m = "run a turn before compacting a session without a rendering template";
        return Err(NanocodeError::InvalidRequest(m.into()));
    }
    s.compaction_cancel.set(Some(c.clone()));
    s.cancellations.get().values().for_each(|x| x.cancel());
    wait_idle(&s, || s.cancellations.get().is_empty()).await;
    let mut ctx = s.lend_conversation().await?;
    let (mut op, mut _guard) = (None, None);
    if let Some(pol) = &s.policy {
        let mut input = json!({"provider":"claude","kind":"compact"});
        if let Some(i) = &inst {
            input["instructions"] = json!(i);
        }
        let (id, adm) = pol
            .admit(durable::candidate_id("compact"), input, true)
            .await?;
        match adm {
            Admission::Completed { .. } => return Ok(()),
            Admission::Failed { error, .. } => {
                return Err(NanocodeError::ReplayedExecutionFailed(error));
            }
            Admission::Cancelled => return Err(NanocodeError::TurnCancelled),
            Admission::Execute | Admission::Resume => {}
        }
        if let Err(e) = pol.begin_attempt(id.clone()).await {
            retire_unstarted(pol.as_ref(), id).await;
            return Err(e);
        }
        (_guard, op) = (Some(AttemptGuard::begin(s.clone())), Some(id));
    }
    let mut j = Journal::default();
    let mut cur = s
        .cursor(
            &mut ctx,
            op.as_deref(),
            s.speed(),
            None,
            HashSet::new(),
            &mut j,
        )
        .await?;
    s.stage_cursor(&mut cur, &mut ctx, &mut j).await?;
    s.flush_journal(&mut j).await?;
    let started = nanocode_platform::now();
    let pl = json!({
        "after_model_call_index": 0, "active_context_tokens": ctx.active_context_tokens,
        "auto_compact_token_limit": cur.threshold,
    });
    State::publish(
        &s.session_events,
        AgentEventKind::ModelCompactionStarted,
        &pl,
    );
    let mode = CompactionMode::Manual(inst.as_deref());
    let res = s
        .compact_locked(&mut ctx, &c, mode, &cur, "manual-compact")
        .await;
    let ns = telemetry::elapsed_ns(started);
    let (kind, pl) = match &res {
        Ok(_) => (
            AgentEventKind::ModelCompactionCompleted,
            State::compacted_payload(0, started),
        ),
        Err(e) => (
            AgentEventKind::ModelCompactionFailed,
            json!({"after_model_call_index": 0, "duration_ns": ns, "error": e.to_string()}),
        ),
    };
    State::publish(&s.session_events, kind, &pl);
    s.publish_round_boundary(&mut ctx).await;
    if let (Some(pol), Some(id)) = (&s.policy, op) {
        if has_disp(&res) {
            s.life.stop();
        } else {
            let cp = snap_json(&s, &ctx).await?;
            let settled = match &res {
                Ok(_) => pol.complete(id, cp, Value::Null).await,
                Err(NanocodeError::TurnCancelled) => pol.cancel(id, cp).await,
                Err(e) => pol.fail(id, cp, e.to_string()).await,
            };
            if settled.is_err() {
                s.life.stop();
            }
            settled.map_err(map_rec)?;
        }
    }
    res.map(|_| ()).map_err(map_rec)
}
pub(super) fn submit(this: &Driver, mut req: BackendPrompt) -> BackendFuture<Result<BackendTurn>> {
    let (s, parent) = (this.state.clone(), nanocode_trace::Span::current());
    Box::pin(async move {
        s.store_prompt_images(&mut req.prompt).await?;
        let has_steer = s.policy.as_ref().is_some_and(|p| p.supports_steering());
        if !req.carried_steers.is_empty() && !has_steer {
            return Err(unsupported(
                "Claude carried steers require an execution policy with steering receipts",
            ));
        }
        for (_, p) in &mut req.carried_steers {
            s.store_prompt_images(p).await?;
        }
        let (tx, rx) = oneshot::channel();
        let task = async move {
            let a = Arc::clone(&s);
            let r = s
                .session()
                .admit(move || Box::pin(admit_prompt(a, req)))
                .await;
            let _ = tx.send(r.and_then(identity).map(AdmittedTurn::turn));
        }
        .instrument(parent);
        spawn_task(Box::pin(task));
        rx.await.unwrap_or(Err(NanocodeError::TurnStopped))
    })
}
async fn admit_prompt(s: Arc<State>, mut req: BackendPrompt) -> Result<AdmittedTurn> {
    if s.life.stopped() {
        return Err(NanocodeError::AgentStopped);
    }
    let res = ImageResolution::of(&s.model());
    let Some(pol) = s.policy.clone() else {
        if req.request_id.is_some() && mutated(Mutation::IdentifiedRefused) {
            return Err(unsupported(
                "Claude request_id requires an attached durability policy",
            ));
        }
        req.prompt = freeze(req.prompt, res, &s.images).await?;
        return Ok(start_turn(&s, req, res, None, Arc::new(Cancellation::default())).await);
    };
    let auto = req.request_id.is_none();
    let cand = req
        .request_id
        .clone()
        .unwrap_or_else(|| durable::candidate_id("turn"));
    let input = json!({"provider":"claude","kind":"prompt","prompt":req.prompt});
    let (id, adm) = pol.admit(cand, input, auto).await?;
    let order = s.admission_order.fetch_add(1, Ordering::SeqCst);
    req.request_id = Some(id.clone());
    req.events = req.events.with_turn_id(id.clone());
    let replay = match adm {
        Admission::Completed { output, checkpoint } => {
            Some(durable::replay(id.clone(), output).map(|c| s.replayed_boundary(c, checkpoint)))
        }
        Admission::Failed { error, .. } => Some(Err(NanocodeError::ReplayedExecutionFailed(error))),
        Admission::Cancelled => Some(Err(NanocodeError::TurnCancelled)),
        Admission::Execute | Admission::Resume => None,
    };
    if let Some(r) = replay {
        return Ok(replay_term(&s, &req.events, id, r));
    }
    let attempt = match pol.begin_attempt(id.clone()).await {
        Ok(()) => Some(AttemptGuard::begin(s.clone())),
        Err(e) => {
            let blocked =
                e.execution_policy_disposition() == Some(ExecutionPolicyDisposition::Retry);
            if blocked
                && req.cancel_on_admission
                && pol.cancel_unstarted(id.clone()).await.unwrap_or(false)
            {
                return Ok(replay_term(
                    &s,
                    &req.events,
                    id,
                    Err(NanocodeError::TurnCancelled),
                ));
            }
            if blocked && s.local_blocker(order) {
                return Ok(defer_turn(s.clone(), pol, req, res, id, order, auto).await);
            }
            if auto {
                retire_unstarted(pol.as_ref(), id).await;
            } else {
                let _ = pol.release(id).await;
            }
            return Err(if blocked && s.life.stopped() {
                NanocodeError::AgentStopped
            } else {
                e
            });
        }
    };
    let (prompt, res) = match freeze_admitted(req.prompt, pol.as_ref(), &id, res, &s.images).await {
        Ok(a) => a,
        Err(e) => {
            fail_begun(&s, pol.as_ref(), id, &e).await;
            return Err(e);
        }
    };
    req.prompt = prompt;
    Ok(start_turn(&s, req, res, attempt, Arc::new(Cancellation::default())).await)
}
pub(super) fn shutdown(this: &Driver) -> BackendFuture<Result<()>> {
    let s = this.state.clone();
    Box::pin(async move {
        let first = s.life.close();
        s.kept.set(None);
        s.kept_changed.notify_waiters();
        if let Some(c) = s.compaction_cancel.get().as_ref() {
            c.cancel();
        }
        s.cancellations.get().values().for_each(|c| c.stop());
        let a = Arc::clone(&s);
        let r = s
            .session()
            .admit(move || Box::pin(finish_shutdown(a, first)))
            .await;
        r.and_then(identity)
    })
}
async fn finish_shutdown(s: Arc<State>, first: bool) -> Result<()> {
    wait_idle(&s, || {
        let cs = s.cancellations.get();
        cs.values().for_each(|c| c.stop());
        cs.is_empty()
    })
    .await;
    let ev = ClaudeLifecycleEvent::SessionEnd {
        reason: "other".into(),
    };
    if first && s.tool_hooks.iter().any(|h| h.handles_lifecycle(&ev)) {
        end_session(&s, ev).await?;
    }
    s.release_local().await
}
async fn end_session(s: &State, event: ClaudeLifecycleEvent) -> Result<()> {
    let Some(opened) = Option::clone(&s.lifecycle_opened.get()) else {
        return Ok(());
    };
    let mut ctx = s.lend_conversation().await?;
    let mut op = None;
    if let Some(pol) = &s.policy {
        let input = json!({"provider":"claude","kind":"session_end"});
        let (id, adm) = pol
            .admit(format!("claude-session-end-{opened}"), input, false)
            .await?;
        if !matches!(adm, Admission::Execute | Admission::Resume) {
            return Ok(());
        }
        pol.begin_attempt(id.clone()).await?;
        op = Some(id);
    }
    let turn_id = op
        .clone()
        .unwrap_or_else(|| durable::candidate_id("session-end"));
    let inv = ClaudeLifecycleInvocation {
        session_id: s.session_id.clone(),
        root_session_id: s.lineage.root_session_id.clone(),
        turn_id,
        event_id: format!("{opened}:session-end"),
        model: s.model(),
        instruction_revision: None,
        event,
    };
    let out = crate::hooks::run_lifecycle_hooks(&s.tool_hooks, &inv, s.policy.as_deref()).await?;
    State::hook_context(&mut ctx, &out);
    if let (Some(pol), Some(id)) = (&s.policy, op) {
        let cp = snap_json(s, &ctx).await?;
        pol.complete(id, cp, Value::Null).await?;
    }
    Ok(())
}
async fn try_steer(
    owner: Arc<State>,
    turns: &mut HashMap<BackendTurnKey, TurnSteering>,
    req_id: Option<String>,
    prompt: Prompt,
) -> Result<bool> {
    if let (Some(pol), Some(id)) = (&owner.policy, &req_id) {
        let (ident, frozen) = owner.steer_identities(&prompt).await?;
        if pol
            .identified_steer_accepted(id.clone(), ident, frozen)
            .await?
        {
            return Ok(true);
        }
        if pol.unfinished_operation(id.clone()).await? {
            return Ok(false);
        }
    }
    let Some((_, t)) = turns
        .iter_mut()
        .filter(|(_, t)| t.accepting)
        .min_by_key(|(k, _)| k.0)
    else {
        return Ok(false);
    };
    owner.steer_turn(t, req_id, prompt).await?;
    Ok(true)
}
pub(super) fn route(
    this: &Driver,
    req: BackendPrompt,
) -> BackendFuture<Result<BackendPromptRoute>> {
    let (s, mut prompt, id) = (
        this.state.clone(),
        req.prompt.clone(),
        req.request_id.clone(),
    );
    let start = this.submit(req);
    Box::pin(async move {
        s.store_prompt_images(&mut prompt).await?;
        if s.life.stopped() {
            return Err(NanocodeError::AgentStopped);
        }
        let owner = Arc::clone(&s);
        let ok = s
            .steering()
            .run(move |turns| Box::pin(try_steer(owner, turns, id, prompt)))
            .await??;
        if ok {
            Ok(BackendPromptRoute::Steered)
        } else {
            start.await.map(BackendPromptRoute::Started)
        }
    })
}
pub(super) fn cancel(this: &Driver, key: BackendTurnKey) -> BackendFuture<Result<()>> {
    let s = this.state.clone();
    Box::pin(async move {
        s.cancellations
            .get()
            .get(&key)
            .ok_or(NanocodeError::TurnNotCancellable)?
            .cancel();
        s.steering()
            .call(move |turns| {
                if let Some(t) = turns.get_mut(&key) {
                    t.accepting = false;
                }
            })
            .await?;
        if s.policy.is_some() {
            wait_idle(&s, || !s.cancellations.get().contains_key(&key)).await;
            if s.life.stopped() {
                return Err(NanocodeError::ExecutionPolicyOwnerStopped);
            }
        }
        Ok(())
    })
}
