use crate::driver::{CLOSING, Inner, Job, OPEN, STOPPED, State, Steer, Turn, emit, prompt_text};
use crate::facts::AntigravityFacts;
use crate::fold::SteerReceipt;
use crate::sim::{Mutation, mutated};
use crate::turn::{INTERRUPTED, effort};
use nanocode_agent_config::configuration::run_failure;
use nanocode_agent_core::{
    CostStatus, ExecutionPolicyDisposition, NanocodeError, Result, SteerReceiptStatus, TurnResult,
    TurnUsage,
    backend::{BackendFuture, BackendPrompt, BackendPromptRoute, BackendTurn, TurnBoundary},
    events::{AgentEventKind, AgentEventPublisher},
    input::Prompt,
};
use nanocode_backend_antigravity_client::{Content, Part};
use nanocode_backend_antigravity_tools::system_message;
use nanocode_durability::{
    Admission, DurableOwner, Error as DurableError, OperationStatus, PayloadReader, agent_error,
    facts::InputKind,
};
use nanocode_sync::future::{Either, select};
use nanocode_sync::{Atom, Signal, mpsc};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

const TRANSPORT: &str = "gemini_sse";
const ORCHESTRATION: &str = "antigravity";

pub(crate) enum Held {
    Placed(String),
    Unplaced(String),
    Seen,
}

fn same_prompt(held: &str, prompt: &Prompt) -> bool {
    let held = serde_json::from_str::<Value>(held).ok();
    held.is_some() && held == serde_json::to_value(prompt).ok()
}

pub(crate) async fn held_steer(facts: &AntigravityFacts, message_id: &str) -> Result<Option<Held>> {
    if mutated(Mutation::FactsSteerFoldIgnored) {
        return Ok(None);
    }
    let id = message_id.to_owned();
    let folded = facts
        .read(move |fold| {
            fold.steer(&id).map(|receipt| match receipt {
                SteerReceipt::Placed(input) => Held::Placed(input.to_owned()),
                SteerReceipt::Unplaced(input) => Held::Unplaced(input.to_owned()),
            })
        })
        .await?;
    if folded.is_some() {
        return Ok(folded);
    }
    let seen = facts
        .holds(InputKind::Steer {
            message_id: Some(message_id.to_owned()),
        })
        .await?;
    Ok(seen.then_some(Held::Seen))
}

const fn unheld(status: SteerReceiptStatus) -> bool {
    matches!(
        status,
        SteerReceiptStatus::Absent | SteerReceiptStatus::Unknown
    )
}

pub(crate) async fn steer_receipt(
    owner: &DurableOwner,
    facts: &AntigravityFacts,
    message_id: String,
    prompt: &Prompt,
) -> Result<SteerReceiptStatus> {
    let journal = owner
        .steer_receipt(message_id.clone(), prompt)
        .await
        .map_err(agent_error)?;
    if !unheld(journal) {
        return Ok(journal);
    }
    Ok(match held_steer(facts, &message_id).await? {
        Some(Held::Placed(held) | Held::Unplaced(held)) if same_prompt(&held, prompt) => {
            SteerReceiptStatus::Accepted
        }
        Some(Held::Seen) => SteerReceiptStatus::Accepted,
        Some(_) => SteerReceiptStatus::Different,
        None => SteerReceiptStatus::Absent,
    })
}

async fn filter_carried(
    facts: &AntigravityFacts,
    steers: &[(String, Prompt)],
) -> Result<Vec<(String, Prompt)>> {
    let mut carried = Vec::with_capacity(steers.len());
    for (message_id, prompt) in steers {
        match held_steer(facts, message_id).await? {
            Some(Held::Placed(held) | Held::Unplaced(held)) if !same_prompt(&held, prompt) => {
                return Err(agent_error(DurableError::SteerConflict {
                    message_id: message_id.clone(),
                }));
            }
            Some(Held::Placed(_) | Held::Seen) => {}
            Some(Held::Unplaced(_)) | None => carried.push((message_id.clone(), prompt.clone())),
        }
    }
    Ok(carried)
}

fn steer_triples(steers: &[(String, Prompt)]) -> Vec<(String, Prompt, Prompt)> {
    steers
        .iter()
        .map(|(message, prompt)| (message.clone(), prompt.clone(), prompt.clone()))
        .collect()
}

async fn accept_carried(
    owner: &DurableOwner,
    operation_id: &str,
    steers: &[(String, Prompt)],
) -> Result<()> {
    for (message_id, prompt) in steers {
        let journal = owner
            .steer_receipt(message_id.clone(), prompt)
            .await
            .map_err(agent_error)?;
        if !unheld(journal) {
            owner
                .carry_steers(
                    operation_id.to_owned(),
                    &[(message_id.clone(), prompt.clone(), prompt.clone())],
                )
                .await
                .map_err(agent_error)?;
        } else {
            owner
                .accept_steer_at(operation_id.to_owned(), 0, prompt, Some(message_id.clone()))
                .await
                .map_err(agent_error)?;
        }
    }
    Ok(())
}

pub(crate) async fn hydrate_payload(
    owner: &DurableOwner,
    payload: Value,
) -> nanocode_durability::Result<(Value, Option<crate::pages::Pages>)> {
    crate::pages::hydrate(PayloadReader::from(owner), payload, &mut HashSet::new()).await
}

fn trailing_request_present(contents: &[Content], text: &str) -> bool {
    let model = contents.iter().rposition(|content| content.role == "model");
    let tail = model.map_or(contents, |last| &contents[last + 1..]);
    let mut matches = tail
        .iter()
        .filter(|content| content.role == "user")
        .flat_map(|content| content.parts.iter())
        .filter_map(|part| part.text.as_deref())
        .filter_map(crate::durability::requested_text);
    if model.is_none() {
        let _ = matches.next();
    }
    matches.any(|held| held == text)
}

pub(crate) fn candidate_id(kind: &str) -> String {
    format!("antigravity-{kind}-{}", nanocode_platform::uuid_v4())
}

pub(crate) fn recovery_error(error: impl std::fmt::Display) -> NanocodeError {
    NanocodeError::execution_policy_with_disposition(
        "antigravity recovery",
        ExecutionPolicyDisposition::Reopen,
        NanocodeError::InvalidCheckpoint(error.to_string()),
    )
}

fn reopen(error: NanocodeError) -> NanocodeError {
    match error.execution_policy_disposition() {
        Some(ExecutionPolicyDisposition::Retry) => recovery_error(error),
        _ => error,
    }
}

fn prepend_queue<T: Clone>(atom: &Atom<Vec<T>>, items: Vec<T>) {
    if items.is_empty() {
        return;
    }
    let mut restored = Some(items);
    atom.update(|queue| {
        if let Some(mut prefix) = restored.take() {
            prefix.append(queue);
            *queue = prefix;
        }
    });
}

enum Ended {
    Finished(Result<TurnResult>),
    Cancelled,
    Stopped,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Output {
    final_message: String,
    #[serde(default)]
    usage: Option<TurnUsage>,
}

impl Inner {
    fn labels(&self) -> (String, String) {
        let profile = self.profile.get();
        (profile.model.clone(), effort(&profile))
    }

    async fn run_on<T: Send + 'static>(
        self: &Arc<Self>,
        tx: &mpsc::UnboundedSender<Job>,
        closed: Result<T>,
        work: impl FnOnce(Arc<Self>) -> BackendFuture<Result<T>> + Send + 'static,
    ) -> Result<T> {
        let (sender, receiver) = nanocode_sync::oneshot::channel();
        let inner = Arc::clone(self);
        let job: Job = Box::new(move || {
            Box::pin(async move {
                drop(sender.send(work(inner).await));
            })
        });
        if tx.send(job).is_err() {
            return Err(NanocodeError::AgentStopped);
        }
        receiver.await.unwrap_or(closed)
    }

    fn stop_and_recover(&self, error: impl std::fmt::Display) -> NanocodeError {
        self.stop();
        recovery_error(error)
    }

    fn emit_input_accepted(
        &self,
        events: &AgentEventPublisher,
        turn_id: &str,
        item_id: String,
        kind: &str,
        request_id: Option<&str>,
        input: &nanocode_agent_core::input::PromptInput,
    ) {
        emit(
            events,
            AgentEventKind::InputAccepted,
            json!({
                "session_id": self.config.session,
                "turn_id": turn_id,
                "item_id": item_id,
                "kind": kind,
                "request_id": request_id,
                "input": input,
            }),
        );
    }

    fn emit_finished(
        &self,
        events: &AgentEventPublisher,
        result: &Result<TurnResult>,
        replayed: bool,
        nanos: u64,
    ) {
        if let Err(error) = result
            && !replayed
        {
            emit(
                events,
                AgentEventKind::RunError,
                json!({"message": error.to_string()}),
            );
        }
        let (status, kind) = match result {
            Ok(_) => ("completed", AgentEventKind::RunCompleted),
            Err(NanocodeError::TurnCancelled | NanocodeError::TurnStopped) => {
                ("cancelled", AgentEventKind::RunFailed)
            }
            Err(_) => ("failed", AgentEventKind::RunFailed),
        };
        let (model, effort) = self.labels();
        let usage = result.as_ref().ok().and_then(TurnResult::usage);
        let cost = usage.and_then(TurnUsage::estimated_cost);
        let mut payload = json!({
            "status": status,
            "model": model,
            "reasoning_mode": "standard",
            "effort": effort,
            "transport": TRANSPORT,
            "orchestration": ORCHESTRATION,
            "replayed": replayed,
            "duration_ms": nanos / 1_000_000,
            "duration_ns": nanos,
            "final_message": result.as_ref().ok().map(TurnResult::final_message),
            "usage": usage,
            "error": result.as_ref().err().map(ToString::to_string),
            "estimated_cost": cost,
            "cost_usd": cost.map(|cost| cost.amount().as_f64()),
            "cost_status": usage.map_or(CostStatus::Other, TurnUsage::cost_status),
        });
        if let Err(error) = result {
            payload["failure"] = json!(run_failure(error));
        }
        emit(events, kind, payload);
    }

    async fn replay(
        &self,
        owner: &DurableOwner,
        id: &str,
        output: Value,
        checkpoint: Option<Value>,
    ) -> Result<TurnResult> {
        let output: Output = serde_json::from_value(output).map_err(recovery_error)?;
        let boundary = match checkpoint {
            Some(payload) => {
                let (payload, _) = hydrate_payload(owner, payload)
                    .await
                    .map_err(recovery_error)?;
                let mut state = State::restored(&payload).map_err(recovery_error)?;
                state.settle();
                TurnBoundary::portable(self.checkpoint_of(&state))
            }
            None => self.boundary(),
        };
        Ok(TurnResult {
            request_id: Some(id.to_owned()),
            turn_id: Some(id.to_owned()),
            final_message: output.final_message,
            usage: output.usage,
            boundary: Some(boundary),
        })
    }

    async fn retire(&self, owner: &DurableOwner, id: &str) {
        if !self.cancel_unstarted(owner, id).await {
            let _ = owner.release_claim(id.to_owned()).await;
        }
    }

    async fn cancel_unstarted(&self, owner: &DurableOwner, id: &str) -> bool {
        match owner.cancel(id.to_owned(), None).await {
            Ok(()) => true,
            Err(DurableError::CancellationCheckpointRequired { .. }) => {
                let settled = self.settled.get();
                matches!(
                    self.write(&settled, |payload| owner
                        .cancel(id.to_owned(), Some(payload)))
                        .await,
                    Ok(Ok(()))
                )
            }
            Err(_) => false,
        }
    }

    pub(crate) async fn admit(self: &Arc<Self>, request: BackendPrompt) -> Result<BackendTurn> {
        if self.life() != OPEN {
            return Err(NanocodeError::AgentStopped);
        }
        if !request.carried_steers.is_empty() && self.config.durable.is_none() {
            return Err(NanocodeError::UnsupportedCapability {
                capability: "carried_steers",
            });
        }
        let automatic = request.request_id.is_none();
        let (id, pending) = match &self.config.durable {
            None => (
                request
                    .request_id
                    .clone()
                    .unwrap_or_else(|| format!("{}-{}", self.config.session, request.key.0)),
                false,
            ),
            Some(owner) => {
                let (id, admission) = match &request.request_id {
                    Some(id) => (
                        id.clone(),
                        owner
                            .admit_typed::<_, Value, Value>(id.clone(), &request.prompt)
                            .await
                            .map_err(agent_error)?,
                    ),
                    None => owner
                        .admit_automatic_typed::<_, Value, Value>(
                            candidate_id("turn"),
                            &request.prompt,
                        )
                        .await
                        .map_err(agent_error)?
                        .into_parts(),
                };
                let events = request.events.clone().with_turn_id(id.clone());
                let terminal = match admission {
                    Admission::Accepted if self.resumes(&id).await? => {
                        return self.enqueue(request, id, true, automatic, events).await;
                    }
                    Admission::Pending => {
                        return self.enqueue(request, id, true, automatic, events).await;
                    }
                    Admission::Accepted => None,
                    Admission::Completed { .. } if mutated(Mutation::ReplayReruns) => None,
                    Admission::Completed { output, checkpoint } => {
                        let checkpoint = checkpoint.filter(|_| !self.facts_only());
                        Some(self.replay(owner, &id, output, checkpoint).await)
                    }
                    Admission::Failed { error, .. } => {
                        Some(Err(NanocodeError::ReplayedExecutionFailed(error)))
                    }
                    Admission::Cancelled => Some(Err(NanocodeError::TurnCancelled)),
                };
                if let Some(result) = terminal {
                    self.emit_finished(&events, &result, true, 0);
                    return Ok(BackendTurn {
                        request_id: Some(id),
                        result: Box::pin(async move { result }),
                    });
                }
                (id, false)
            }
        };
        let events = request.events.clone().with_turn_id(id.clone());
        self.enqueue(request, id, pending, automatic, events).await
    }

    async fn enqueue(
        self: &Arc<Self>,
        request: BackendPrompt,
        id: String,
        pending: bool,
        automatic: bool,
        events: AgentEventPublisher,
    ) -> Result<BackendTurn> {
        let mut carried = Vec::new();
        if let Some(owner) = &self.config.durable
            && !request.carried_steers.is_empty()
        {
            if let Some(facts) = self.only_facts() {
                match filter_carried(facts, &request.carried_steers).await {
                    Ok(steers) => carried = steers,
                    Err(error) => {
                        self.retire(owner, &id).await;
                        return Err(error);
                    }
                }
            } else if mutated(Mutation::CarryBeforeAttempt) {
                let steers = steer_triples(&request.carried_steers);
                if let Err(error) = owner.carry_steers(id.clone(), &steers).await {
                    self.retire(owner, &id).await;
                    return Err(agent_error(error));
                }
            } else {
                carried = request.carried_steers.clone();
            }
        }
        let cancel = Signal::new();
        if request.cancel_on_admission {
            cancel.fire();
        }
        let turn = Arc::new(Turn {
            key: request.key.0,
            id: id.clone(),
            host_context: self
                .config
                .host_context
                .clone()
                .unwrap_or_else(|| Arc::from(id.as_str())),
            pending,
            automatic,
            cancel,
            stop: Signal::new(),
            started: AtomicBool::new(false),
            accepting: AtomicBool::new(!request.cancel_on_admission),
            calls: AtomicU32::new(0),
            steered: AtomicU32::new(0),
            steers: Atom::default(),
            preempt: nanocode_sync::watch::Sender::new(0),
            carried,
            settled: Signal::new(),
            events: events.clone(),
        });
        self.turns.update(|turns| {
            turns.insert(turn.key, Arc::clone(&turn));
        });
        self.emit_input_accepted(
            &events,
            &id,
            format!("{id}:prompt"),
            "prompt",
            request
                .request_id
                .as_deref()
                .or(self.config.durable.as_ref().map(|_| id.as_str())),
            &request.prompt.instruction,
        );
        let (sender, receiver) = nanocode_sync::oneshot::channel();
        let inner = Arc::clone(self);
        let job_turn = Arc::clone(&turn);
        let prompt = request.prompt;
        let job: Job = Box::new(move || {
            Box::pin(async move {
                let result = inner.run_turn(&job_turn, &prompt).await;
                inner.turns.update(|turns| {
                    turns.remove(&job_turn.key);
                });
                job_turn.settled.fire();
                drop(sender.send(result));
            })
        });
        if self.jobs.send(job).is_err() {
            self.turns.update(|turns| {
                turns.remove(&turn.key);
            });
            if let Some(owner) = &self.config.durable {
                let _ = owner.release_claim(id).await;
            }
            return Err(NanocodeError::AgentStopped);
        }
        Ok(BackendTurn {
            request_id: Some(id),
            result: Box::pin(
                async move { receiver.await.unwrap_or(Err(NanocodeError::TurnStopped)) },
            ),
        })
    }

    async fn run_turn(self: &Arc<Self>, turn: &Turn, prompt: &Prompt) -> Result<TurnResult> {
        let started = nanocode_platform::now();
        let result = self
            .origin(Some(Arc::clone(&turn.host_context)))
            .scope(self.attempt(turn, prompt))
            .await;
        let nanos =
            u64::try_from(nanocode_platform::elapsed(started).as_nanos()).unwrap_or(u64::MAX);
        self.emit_finished(&turn.events, &result, false, nanos);
        result
    }

    async fn attempt(self: &Arc<Self>, turn: &Turn, prompt: &Prompt) -> Result<TurnResult> {
        let Some(owner) = &self.config.durable else {
            if turn.cancel.is_fired() {
                return Err(NanocodeError::TurnCancelled);
            }
            if self.life() != OPEN {
                return Err(NanocodeError::TurnStopped);
            }
            turn.started.store(true, Ordering::SeqCst);
            self.config.nano.begin_turn();
            self.emit_started(turn, prompt);
            let ended = self.run(turn, prompt, self.settled_state()).await;
            return self.settle_local(ended).await;
        };
        if turn.cancel.is_fired() {
            if mutated(Mutation::CancelAdmissionSkipsAttempt) {
                self.retire(owner, &turn.id).await;
                return Err(NanocodeError::TurnCancelled);
            }
            if !(turn.pending && self.facts_only()) && self.cancel_unstarted(owner, &turn.id).await
            {
                return Err(NanocodeError::TurnCancelled);
            }
        }
        if self.life() != OPEN {
            let _ = owner.release_claim(turn.id.clone()).await;
            return Err(match self.life() {
                STOPPED => NanocodeError::ExecutionPolicyOwnerStopped,
                _ => NanocodeError::TurnStopped,
            });
        }
        if let Err(error) = owner.begin_attempt(turn.id.clone()).await {
            let error = agent_error(error);
            if turn.automatic {
                self.retire(owner, &turn.id).await;
            } else {
                let _ = owner.release_claim(turn.id.clone()).await;
            }
            return Err(error);
        }
        if !turn.carried.is_empty() && !turn.cancel.is_fired() {
            let accepted = if self.facts_only() {
                accept_carried(owner, &turn.id, &turn.carried).await
            } else {
                let steers = steer_triples(&turn.carried);
                owner
                    .carry_steers(turn.id.clone(), &steers)
                    .await
                    .map(drop)
                    .map_err(agent_error)
            };
            if let Err(error) = accepted {
                return Err(self.stop_and_recover(error));
            }
        }
        if !turn.pending
            && let Err(error) = self.close_folded_round().await
        {
            return Err(self.stop_and_recover(error));
        }
        let state = match self.resumed(owner, turn, prompt).await {
            Ok(state) => state,
            Err(error) => return Err(self.stop_and_recover(error)),
        };
        if turn.cancel.is_fired() {
            self.save(&state);
            return self.settle(owner, turn, Ended::Cancelled).await;
        }
        if !mutated(Mutation::SteerBoundaryPerProcess) {
            let started = owner
                .model_calls_started(turn.id.clone())
                .await
                .map_err(|error| self.stop_and_recover(agent_error(error)))?;
            let calls = if state.operation.as_deref() == Some(turn.id.as_str()) {
                state.progress.calls.max(started)
            } else {
                started
            };
            turn.calls.store(calls, Ordering::SeqCst);
        }
        turn.started.store(true, Ordering::SeqCst);
        self.config.nano.begin_turn();
        self.emit_started(turn, prompt);
        let ended = self.run(turn, prompt, state).await;
        self.settle(owner, turn, ended).await
    }

    pub(crate) fn settled_state(&self) -> State {
        State::clone(&self.settled.get())
    }

    async fn resumed(&self, owner: &DurableOwner, turn: &Turn, prompt: &Prompt) -> Result<State> {
        if !turn.pending {
            return Ok(self.settled_state());
        }
        if self.facts_only() {
            return self.facts_resumed(turn, prompt).await;
        }
        let Some(continuation) = owner
            .continuation(turn.id.clone())
            .await
            .map_err(agent_error)?
        else {
            return Ok(self.settled_state());
        };
        let payload = owner
            .load_payload(continuation)
            .await
            .map_err(agent_error)?
            .decode::<Value>()
            .map_err(agent_error)?;
        let (payload, pages) = hydrate_payload(owner, payload).await.map_err(agent_error)?;
        let state = State::restored(&payload)?;
        if let Some(pages) = pages {
            drop(self.pages.put(pages));
        }
        Ok(state)
    }

    fn emit_started(&self, turn: &Turn, prompt: &Prompt) {
        let (model, effort) = self.labels();
        emit(
            &turn.events,
            AgentEventKind::RunStarted,
            json!({
                "mode": ORCHESTRATION,
                "model": model,
                "reasoning_mode": "standard",
                "effort": effort,
                "transport": TRANSPORT,
                "orchestration": ORCHESTRATION,
                "websocket_url": "",
                "workspace": self.config.workspace,
                "instruction_bytes": prompt.text_bytes(),
            }),
        );
    }

    async fn run(self: &Arc<Self>, turn: &Turn, prompt: &Prompt, state: State) -> Ended {
        let work = Box::pin(self.turn(state, prompt, turn, &turn.id));
        let signals = Box::pin(select(
            Box::pin(turn.cancel.wait()),
            Box::pin(turn.stop.wait()),
        ));
        match select(work, signals).await {
            Either::Left((result, _)) => {
                if !mutated(Mutation::CellsOutliveTurn) {
                    self.config.nano.cancel_turn().await;
                }
                Ended::Finished(result)
            }
            Either::Right((Either::Left(_), _)) if self.life() == OPEN => Ended::Cancelled,
            Either::Right(_) => Ended::Stopped,
        }
    }

    async fn settle_local(&self, ended: Ended) -> Result<TurnResult> {
        let mut state = self.load();
        let result = match ended {
            Ended::Finished(Ok(done)) => {
                state.settle();
                self.commit_settled(state);
                return Ok(TurnResult {
                    boundary: Some(self.boundary()),
                    ..done
                });
            }
            Ended::Finished(Err(error)) => Err(error),
            Ended::Cancelled => {
                self.config.nano.cancel_turn().await;
                Err(NanocodeError::TurnCancelled)
            }
            Ended::Stopped => Err(NanocodeError::TurnStopped),
        };
        state.close_calls(INTERRUPTED);
        state.settle();
        self.commit_settled(state);
        result
    }

    async fn settle(&self, owner: &DurableOwner, turn: &Turn, ended: Ended) -> Result<TurnResult> {
        let id = turn.id.clone();
        let mut state = self.load();
        let (written, keep) = match ended {
            Ended::Finished(Err(error)) if error.execution_policy_disposition().is_some() => {
                self.stop();
                return Err(reopen(error));
            }
            Ended::Stopped => {
                return match owner.release_claim(id).await {
                    Ok(()) => Err(NanocodeError::TurnStopped),
                    Err(error) => {
                        self.stop();
                        Err(reopen(agent_error(error)))
                    }
                };
            }
            Ended::Finished(Err(error))
                if matches!(error, NanocodeError::TurnStopped)
                    || matches!(&error, NanocodeError::Response(resp) if resp.retryable()) =>
            {
                let message = error.to_string();
                self.save(&self.settled_state());
                let written = owner.fail_attempt(id.clone(), message).await;
                (written.map(|()| Err(error)), false)
            }
            Ended::Finished(Ok(done)) => {
                state.settle();
                let output = json!({"final_message": done.final_message, "usage": done.usage});
                let written = self
                    .write(&state, |payload| {
                        owner.complete(id.clone(), payload, &output)
                    })
                    .await?;
                (written.map(|()| Ok(done)), true)
            }
            Ended::Cancelled => {
                self.config.nano.cancel_turn().await;
                if let Err(error) = self.abandon_calls(&state.open_ids(&id), INTERRUPTED).await {
                    return Err(self.stop_and_recover(error));
                }
                state.close_calls(INTERRUPTED);
                state.settle();
                let written = self
                    .write(&state, |payload| owner.cancel(id.clone(), Some(payload)))
                    .await?;
                (written.map(|()| Err(NanocodeError::TurnCancelled)), true)
            }
            Ended::Finished(Err(error)) => {
                if let Err(abandoned) = self.abandon_calls(&state.open_ids(&id), INTERRUPTED).await
                {
                    return Err(self.stop_and_recover(abandoned));
                }
                state.close_calls(INTERRUPTED);
                state.settle();
                let message = error.to_string();
                let written = self
                    .write(&state, |payload| owner.fail(id.clone(), payload, message))
                    .await?;
                (written.map(|()| Err(error)), true)
            }
        };
        match written {
            Ok(result) => {
                if keep {
                    self.commit_settled(state);
                }
                result.map(|done| TurnResult {
                    boundary: Some(self.boundary()),
                    ..done
                })
            }
            Err(error) => Err(self.recover_failure(owner, id, agent_error(error)).await),
        }
    }

    async fn recover_failure(
        &self,
        owner: &DurableOwner,
        id: String,
        error: NanocodeError,
    ) -> NanocodeError {
        if matches!(
            error.execution_policy_disposition(),
            Some(ExecutionPolicyDisposition::Reopen | ExecutionPolicyDisposition::Fatal)
        ) {
            self.stop();
            return error;
        }
        let recovered = match owner.recover_failure(id).await {
            Ok(Some(OperationStatus::Failed { error, .. })) => {
                NanocodeError::ReplayedExecutionFailed(error)
            }
            Ok(Some(OperationStatus::Cancelled { .. })) => NanocodeError::TurnCancelled,
            Ok(Some(OperationStatus::Pending | OperationStatus::Completed { .. })) => {
                NanocodeError::execution_policy_with_disposition(
                    "durable operation recovery",
                    ExecutionPolicyDisposition::Retry,
                    error,
                )
            }
            Ok(None) => error,
            Err(error) => agent_error(error),
        };
        self.stop();
        reopen(recovered)
    }

    pub(crate) async fn route(
        self: &Arc<Self>,
        request: BackendPrompt,
    ) -> Result<BackendPromptRoute> {
        if self.life() != OPEN {
            return Err(NanocodeError::AgentStopped);
        }
        let unfinished = match (&self.config.durable, &request.request_id) {
            (Some(owner), Some(id)) => {
                if owner
                    .identified_steer_accepted(id.clone(), &request.prompt)
                    .await
                    .map_err(agent_error)?
                {
                    return Ok(BackendPromptRoute::Steered);
                }
                owner
                    .unfinished_operation(id.clone())
                    .await
                    .map_err(agent_error)?
            }
            _ => false,
        };
        let running = self
            .turns
            .get()
            .values()
            .find(|turn| {
                turn.accepting.load(Ordering::SeqCst) && turn.started.load(Ordering::SeqCst)
            })
            .map(|turn| turn.key);
        if !unfinished && let Some(key) = running {
            match self
                .steer(key, request.request_id.clone(), request.prompt.clone())
                .await
            {
                Ok(()) => return Ok(BackendPromptRoute::Steered),
                Err(NanocodeError::TurnNotSteerable) => {}
                Err(error) => return Err(error),
            }
        }
        let begun = request.begun.clone();
        let turn = self.admit(request).await?;
        if let Some(begun) = begun {
            begun().await?;
        }
        Ok(BackendPromptRoute::Started(turn))
    }

    fn running(&self, key: u64) -> Result<Arc<Turn>> {
        self.turns
            .get()
            .get(&key)
            .filter(|turn| {
                turn.accepting.load(Ordering::SeqCst) && turn.started.load(Ordering::SeqCst)
            })
            .cloned()
            .ok_or(NanocodeError::TurnNotSteerable)
    }

    pub(crate) async fn close_steer_admission(self: &Arc<Self>, turn: &Turn) -> Result<()> {
        turn.accepting.store(false, Ordering::SeqCst);
        std::sync::atomic::fence(Ordering::SeqCst);
        if self.config.durable.is_none() || mutated(Mutation::SteerCloseSkipsDrain) {
            return Ok(());
        }
        self.run_on(&self.steer_jobs, Err(NanocodeError::AgentStopped), |_| {
            Box::pin(async { Ok(()) })
        })
        .await
    }

    pub(crate) async fn steer(
        self: &Arc<Self>,
        key: u64,
        id: Option<String>,
        prompt: Prompt,
    ) -> Result<()> {
        if mutated(Mutation::SteerOrderBroken) {
            return self.steer_now(key, id, prompt).await;
        }
        self.run_on(
            &self.steer_jobs,
            Err(NanocodeError::TurnNotSteerable),
            move |inner| Box::pin(async move { inner.steer_now(key, id, prompt).await }),
        )
        .await
    }

    async fn steer_now(&self, key: u64, id: Option<String>, prompt: Prompt) -> Result<()> {
        let turn = self.running(key)?;
        let (index, after) = match &self.config.durable {
            Some(owner) => {
                let after = turn.calls.load(Ordering::SeqCst);
                let races = mutated(Mutation::SteerBoundaryRaces);
                let racy = races || mutated(Mutation::SteerBoundaryPerProcess);
                if races {
                    nanocode_platform::sleep(std::time::Duration::from_millis(20)).await;
                }
                let accepted = match (racy, &id) {
                    (true, Some(message)) => owner
                        .accept_identified_steer(
                            turn.id.clone(),
                            message.clone(),
                            after,
                            &prompt,
                            &prompt,
                        )
                        .await
                        .map(|index| index.map(|index| (index, after))),
                    (true, None) => owner
                        .accept_steer(turn.id.clone(), after, &prompt, None)
                        .await
                        .map(|index| index.map(|index| (index, after))),
                    (false, Some(message)) => {
                        owner
                            .accept_identified_steer_at(
                                turn.id.clone(),
                                message.clone(),
                                after,
                                &prompt,
                                &prompt,
                            )
                            .await
                    }
                    (false, None) => {
                        owner
                            .accept_steer_at(turn.id.clone(), after, &prompt, None)
                            .await
                    }
                };
                match accepted.map_err(agent_error)? {
                    Some((index, boundary)) => (Some(index), Some(boundary)),
                    None => return Ok(()),
                }
            }
            None => (None, None),
        };
        let steer = Steer {
            index,
            after,
            bound: None,
            id: id.clone(),
            prompt: prompt.clone(),
        };
        if mutated(Mutation::SteerOrderBroken) && index == Some(1) {
            nanocode_platform::sleep(std::time::Duration::from_millis(20)).await;
        }
        turn.steers.update(|steers| steers.push(steer.clone()));
        std::sync::atomic::fence(Ordering::SeqCst);
        let withdrawn = !turn.accepting.load(Ordering::SeqCst)
            && turn.steers.update(|steers| {
                steers
                    .iter()
                    .position(|s| s.index == index && s.id.as_deref() == id.as_deref())
                    .map(|pos| steers.remove(pos))
                    .is_some()
            });
        if withdrawn {
            if let (Some(owner), Some(index)) = (&self.config.durable, index) {
                owner
                    .withdraw_steer(turn.id.clone(), index)
                    .await
                    .map_err(agent_error)?;
            }
            return Err(NanocodeError::TurnNotSteerable);
        }
        turn.preempt
            .send_modify(|generation| *generation = generation.wrapping_add(1));
        let item = id
            .clone()
            .unwrap_or_else(|| nanocode_platform::uuid_v7().to_string());
        self.emit_input_accepted(
            &turn.events,
            &turn.id,
            format!("{}:steer:{item}", turn.id),
            "steer",
            id.as_deref(),
            &prompt.instruction,
        );
        Ok(())
    }

    pub(crate) async fn withdraw_steer(self: &Arc<Self>, key: u64, id: &str) -> Result<bool> {
        if mutated(Mutation::SteerOrderBroken) {
            return self.withdraw_steer_now(key, id).await;
        }
        let id = id.to_owned();
        self.run_on(&self.steer_jobs, Ok(false), move |inner| {
            Box::pin(async move { inner.withdraw_steer_now(key, &id).await })
        })
        .await
    }

    async fn withdraw_steer_now(&self, key: u64, id: &str) -> Result<bool> {
        let Some(turn) = self.turns.get().get(&key).cloned() else {
            return Ok(false);
        };
        let Some(steer) = turn.steers.update(|steers| {
            steers
                .iter()
                .position(|steer| steer.id.as_deref() == Some(id))
                .map(|pos| steers.remove(pos))
        }) else {
            return Ok(false);
        };
        if let (Some(owner), Some(index)) = (&self.config.durable, steer.index) {
            owner
                .withdraw_steer(turn.id.clone(), index)
                .await
                .map_err(agent_error)?;
        }
        Ok(true)
    }

    pub(crate) async fn retain_steers(&self, state: &mut State, turn: &Turn) -> Result<()> {
        let unplaced = self.unplaced.take().unwrap_or_default();
        let retained = match &self.config.durable {
            Some(owner) => owner
                .retained_steers(turn.id.clone())
                .await
                .map_err(agent_error)?,
            None => Vec::new(),
        };
        let retained_ids: HashSet<&str> = retained
            .iter()
            .filter_map(|steer| steer.state.message_id.as_deref())
            .collect();
        for (id, input) in &unplaced {
            if retained_ids.contains(id.as_str()) {
                continue;
            }
            let prompt: Prompt = serde_json::from_str(input).map_err(recovery_error)?;
            turn.steers.update(|steers| {
                steers.push(Steer {
                    index: None,
                    after: None,
                    bound: None,
                    id: Some(id.clone()),
                    prompt: prompt.clone(),
                });
            });
        }
        let Some(owner) = &self.config.durable else {
            return Ok(());
        };
        let allow_duplicates = mutated(Mutation::SteerRetainDuplicates);
        for steer in retained {
            if let Some(&(index, call)) = state
                .progress
                .steers
                .iter()
                .find(|&&(index, _)| index == steer.index)
            {
                if steer.state.model_call_index.is_none() {
                    owner
                        .bind_steer(turn.id.clone(), index, call)
                        .await
                        .map_err(agent_error)?;
                }
                continue;
            }
            if let Some(bound) = steer.state.model_call_index {
                if bound <= state.progress.calls {
                    continue;
                }
                if let (Some(facts), Some(id)) = (self.only_facts(), &steer.state.message_id)
                    && matches!(held_steer(facts, id).await?, Some(Held::Placed(_)))
                {
                    continue;
                }
            }
            let prompt: Prompt = owner
                .load_payload(steer.state.input.clone())
                .await
                .map_err(agent_error)?
                .decode()
                .map_err(recovery_error)?;
            if steer.state.model_call_index.is_some()
                && steer.state.message_id.is_none()
                && self.facts_only()
                && trailing_request_present(&state.contents, &prompt_text(&prompt.instruction))
            {
                continue;
            }
            turn.steers.update(|steers| {
                if !allow_duplicates
                    && steers
                        .iter()
                        .any(|existing| existing.index == Some(steer.index))
                {
                    return;
                }
                steers.push(Steer {
                    index: Some(steer.index),
                    after: Some(steer.state.accepted_after_model_call_index),
                    bound: steer.state.model_call_index,
                    id: steer.state.message_id.clone(),
                    prompt: prompt.clone(),
                });
            });
        }
        Ok(())
    }

    pub(crate) async fn inject_steers(
        &self,
        state: &mut State,
        turn: &Turn,
        call: u32,
        only_bound: bool,
    ) -> Result<Vec<Steer>> {
        let ordered = !mutated(Mutation::SteerOrderBroken);
        let steers = turn.steers.update(|pending| {
            if ordered {
                pending.sort_by_key(|steer| steer.index.unwrap_or(u32::MAX));
            }
            let (mut ready, mut deferred, mut blocked) = (Vec::new(), Vec::new(), false);
            for steer in std::mem::take(pending) {
                let unbound_ok = !only_bound && steer.after.is_none_or(|after| after < call);
                if steer.index.is_none() {
                    if unbound_ok {
                        ready.push(steer);
                    } else {
                        deferred.push(steer);
                    }
                    continue;
                }
                let eligible = !(blocked && ordered)
                    && match steer.bound {
                        Some(bound) => bound == call,
                        None => unbound_ok,
                    };
                if eligible {
                    ready.push(steer);
                } else {
                    blocked = true;
                    deferred.push(steer);
                }
            }
            *pending = deferred;
            ready
        });
        let notices = if only_bound {
            Vec::new()
        } else {
            self.notices.update(std::mem::take)
        };
        if steers.is_empty() && notices.is_empty() {
            return Ok(Vec::new());
        }
        struct Restore<'a> {
            steers: &'a Atom<Vec<Steer>>,
            notices: &'a Atom<Vec<String>>,
            pending: Option<(Vec<Steer>, Vec<String>)>,
        }
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                if let Some((steers, notices)) = self.pending.take() {
                    prepend_queue(self.steers, steers);
                    prepend_queue(self.notices, notices);
                }
            }
        }
        let mut guard = Restore {
            steers: &turn.steers,
            notices: &self.notices,
            pending: Some((steers, notices)),
        };
        let mut prepared = Vec::new();
        if let Some((steers, _)) = guard.pending.as_ref() {
            for steer in steers {
                prepared.push(
                    crate::images::store_prompt_parts(
                        &self.config.images,
                        &steer.prompt.instruction,
                    )
                    .await?,
                );
            }
        }
        let (steers, notices) = guard.pending.take().unwrap_or_default();
        if !steers.is_empty() {
            self.config.nano.settle_preempt();
        }
        let mut parts: Vec<_> = notices.into_iter().map(Part::text).collect();
        for (steer, (text, attachments)) in steers.iter().zip(prepared) {
            if let Some(revision) = steer.prompt.instruction_revision()
                && !mutated(Mutation::SteerRevisionIgnored)
            {
                state.progress.instruction_revision = Some(revision);
            }
            state.requests.push(text.clone());
            parts.push(Part::text(crate::prompts::user_request(
                &text,
                &nanocode_backend_antigravity_tools::local_timestamp(
                    nanocode_platform::system_time(),
                ),
                None,
            )));
            parts.extend(attachments);
            if let Some(index) = steer.index {
                state.progress.steers.push((index, call));
            }
        }
        if mutated(Mutation::RunSteeredEarly) {
            Self::report_steers(turn, &steers);
        }
        state.step += 1;
        match Arc::make_mut(&mut state.contents).last_mut() {
            Some(last)
                if last.role == "user"
                    && (last
                        .parts
                        .iter()
                        .all(|part| part.function_response.is_none())
                        || mutated(Mutation::SteerJoinsResponses)) =>
            {
                if let Some(transcript) = state.transcript.as_mut() {
                    transcript.push(Content::user(parts.clone()));
                }
                last.parts_mut().extend(parts);
            }
            _ => state.push(Content::user(parts)),
        }
        Ok(steers)
    }

    pub(crate) fn report_steers(turn: &Turn, steers: &[Steer]) {
        for steer in steers {
            let steered = turn.steered.fetch_add(1, Ordering::SeqCst) + 1;
            let mut data = json!({
                "steer_index": steer.index.unwrap_or(steered),
                "instruction_bytes": steer.prompt.text_bytes(),
            });
            if let Some(id) = &steer.id {
                data["message_id"] = json!(id);
            }
            if !mutated(Mutation::RunSteeredMissing) {
                emit(&turn.events, AgentEventKind::RunSteered, data);
            }
        }
    }

    pub(crate) async fn bind_steers(&self, turn: &Turn, steers: &[Steer], call: u32) -> Result<()> {
        let Some(owner) = &self.config.durable else {
            return Ok(());
        };
        for steer in steers {
            if let Some(index) = steer.index
                && steer.bound != Some(call)
            {
                owner
                    .bind_steer(turn.id.clone(), index, call)
                    .await
                    .map_err(agent_error)?;
            }
            if let Some(id) = &steer.id {
                self.fact_steer(&turn.id, id, &steer.prompt).await?;
            }
        }
        Ok(())
    }

    pub(crate) async fn cancel(&self, key: u64) -> Result<()> {
        let turn = self
            .turns
            .get()
            .get(&key)
            .cloned()
            .ok_or(NanocodeError::TurnNotCancellable)?;
        turn.accepting.store(false, Ordering::SeqCst);
        turn.cancel.fire();
        if self.config.durable.is_some() {
            turn.settled.wait().await;
            if self.life() == STOPPED {
                return Err(NanocodeError::ExecutionPolicyOwnerStopped);
            }
        }
        Ok(())
    }

    pub(crate) async fn cancel_active(&self) -> Result<()> {
        let active = self
            .turns
            .get()
            .values()
            .find(|turn| turn.started.load(Ordering::SeqCst))
            .map(|turn| turn.key);
        match active {
            Some(key) => self.cancel(key).await,
            None => Ok(()),
        }
    }

    pub(crate) async fn shutdown(self: &Arc<Self>) -> Result<()> {
        if self
            .life
            .compare_exchange(OPEN, CLOSING, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
            && self.life() == CLOSING
        {
            return Ok(());
        }
        for turn in self.turns.get().values() {
            turn.accepting.store(false, Ordering::SeqCst);
            turn.stop.fire();
        }
        let _ = self
            .run_on(&self.jobs, Ok(()), |_| Box::pin(async { Ok(()) }))
            .await;
        self.config.nano.shutdown().await;
        if let Some(facts) = &self.config.facts {
            facts.close().await?;
        }
        match &self.config.durable {
            Some(owner) => owner.shutdown().await.map_err(agent_error),
            None => Ok(()),
        }
    }

    pub(crate) async fn persist_initial(&self) -> Result<()> {
        let Some(owner) = &self.config.durable else {
            return Ok(());
        };
        if self.config.committed || self.initialized.load(Ordering::SeqCst) {
            return Ok(());
        }
        let settled = self.settled.get();
        self.write(&settled, |payload| owner.commit_checkpoint(payload))
            .await?
            .map_err(agent_error)?;
        self.initialized.store(true, Ordering::SeqCst);
        Ok(())
    }

    pub(crate) async fn discard_initial(&self) -> Result<()> {
        match &self.config.durable {
            Some(owner) if self.initialized.load(Ordering::SeqCst) => {
                owner.discard_unused().await.map_err(agent_error)
            }
            _ => Ok(()),
        }
    }

    pub(crate) async fn queue_compaction(
        self: &Arc<Self>,
        instructions: Option<String>,
    ) -> Result<()> {
        self.run_on(&self.jobs, Err(NanocodeError::TurnStopped), move |inner| {
            Box::pin(async move { inner.compaction(instructions.as_deref()).await })
        })
        .await
    }

    async fn compaction(&self, instructions: Option<&str>) -> Result<()> {
        if self.life() != OPEN {
            return Err(NanocodeError::AgentStopped);
        }
        let mut state = self.settled_state();
        if state.contents.is_empty() {
            return Ok(());
        }
        let events = self.config.events.clone();
        let Some(owner) = &self.config.durable else {
            self.compaction_origin(None)
                .scope(self.compact(&mut state, &events, instructions))
                .await?;
            self.commit_settled(state);
            return Ok(());
        };
        let mut input = json!({"provider": crate::harness::FAMILY, "kind": "compact"});
        if let Some(instructions) = instructions {
            input["instructions"] = json!(instructions);
        }
        let (id, admission) = owner
            .admit_automatic_typed::<_, Value, Value>(candidate_id("compact"), &input)
            .await
            .map_err(agent_error)?
            .into_parts();
        match admission {
            Admission::Completed { .. } => return Ok(()),
            Admission::Failed { error, .. } => {
                return Err(NanocodeError::ReplayedExecutionFailed(error));
            }
            Admission::Cancelled => return Err(NanocodeError::TurnCancelled),
            Admission::Accepted | Admission::Pending => {}
        }
        if let Err(error) = owner.begin_attempt(id.clone()).await {
            self.retire(owner, &id).await;
            return Err(agent_error(error));
        }
        let result = self
            .compaction_origin(Some(Arc::from(id.as_str())))
            .scope(self.compact(&mut state, &events, instructions))
            .await;
        if result.is_ok()
            && let Err(error) = self.fact_compacted(&id, &state, false).await
        {
            return Err(self.stop_and_recover(error));
        }
        let written = match &result {
            Err(error) if error.execution_policy_disposition().is_some() => {
                self.stop();
                return result.map_err(reopen);
            }
            Ok(()) => {
                self.write(&state, |payload| {
                    owner.complete(id.clone(), payload, &Value::Null)
                })
                .await?
            }
            Err(error) => {
                let message = error.to_string();
                let settled = self.settled_state();
                self.write(&settled, |payload| owner.fail(id.clone(), payload, message))
                    .await?
            }
        };
        if let Err(error) = written {
            return Err(self.recover_failure(owner, id, agent_error(error)).await);
        }
        if result.is_ok() {
            self.commit_settled(state);
        }
        result
    }

    pub(crate) async fn append_notice(
        self: &Arc<Self>,
        text: String,
        prefix: Option<String>,
    ) -> Result<bool> {
        let notice = system_message(&text);
        if !self.turns.get().is_empty() {
            self.notices.update(|notices| notices.push(notice.clone()));
            return Ok(true);
        }
        self.run_on(&self.jobs, Err(NanocodeError::TurnStopped), move |inner| {
            Box::pin(async move { inner.commit_notice(notice, prefix).await })
        })
        .await
    }

    async fn commit_notice(&self, notice: String, prefix: Option<String>) -> Result<bool> {
        if self.life() != OPEN {
            return Err(NanocodeError::AgentStopped);
        }
        let mut state = self.settled_state();
        let repeated = prefix.as_deref().is_some_and(|prefix| {
            state
                .contents
                .iter()
                .rev()
                .filter(|content| content.role == "user")
                .flat_map(|content| content.parts.iter().rev())
                .filter_map(|part| part.text.as_deref())
                .find(|text| text.contains(prefix))
                .is_some_and(|latest| latest.trim_end().ends_with(notice.trim_end()))
        });
        if repeated {
            return Ok(false);
        }
        state.step += 1;
        state.push(Content::user(vec![Part::text(notice)]));
        if self.facts_only() {
            self.sync_facts(&candidate_id("notice"), &state.contents)
                .await?;
        }
        if let Some(owner) = &self.config.durable {
            self.write(&state, |payload| owner.commit_checkpoint(payload))
                .await?
                .map_err(agent_error)?;
        }
        self.commit_settled(state);
        Ok(true)
    }
}
