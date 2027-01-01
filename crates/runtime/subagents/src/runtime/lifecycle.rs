use super::*;

impl Registry {
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn attach_started<'a>(
        self: &'a Arc<Self>,
        root: &'a str,
        id: AgentId,
        agent: Agent,
        events: AgentEvents,
        model: Option<ModelSelection>,
        thinking: Option<Thinking>,
        reasoning_mode: ReasoningMode,
        schema: String,
    ) -> RegistryFuture<'a, IoResult<()>> {
        Box::pin(async move {
            let checkpoint = if self.store_for(root).is_some() {
                match agent.checkpoint().await {
                    Ok(snapshot) => Some(snapshot),
                    Err(error) => {
                        let _ = agent.shutdown().await;
                        return Err(Error::other(error));
                    }
                }
            } else {
                None
            };
            let reg = Arc::clone(self);
            let updates = self.updates.clone();
            let (start, ready) = oneshot::channel();
            let attached = self
                .with_state(root, move |state, root| {
                    let Some(s) = state
                        .scopes
                        .get_mut(root)
                        .and_then(|sc| sc.sessions.get_mut(&id))
                        .filter(|s| {
                            matches!(s.status, AgentStatus::Pending)
                                && matches!(s.stored_runtime, StoredRuntime::Unstarted(_))
                        })
                    else {
                        return Err(agent);
                    };
                    let contract = match &s.stored_runtime {
                        StoredRuntime::Unstarted(u) if u.assign => harness::Contract::Pending {
                            assignment: Some(crate::model::agent_prompt(
                                id,
                                &s.descriptor.task,
                                s.descriptor.budget_usd,
                            )),
                        },
                        StoredRuntime::Unstarted(u)
                            if u.reopened && !mutated(Mutation::FactsReopenPending) =>
                        {
                            harness::Contract::Delivered
                        }
                        _ => harness::Contract::Pending { assignment: None },
                    };
                    s.descriptor.model = model;
                    s.descriptor.thinking = thinking;
                    s.descriptor.reasoning_mode = reasoning_mode;
                    let event_task = forward_events(
                        root.to_owned(),
                        id,
                        s.descriptor.parent,
                        events,
                        ready,
                        Arc::downgrade(&reg),
                        updates,
                    );
                    let (harness, harness_task) = harness::spawn(
                        root.to_owned(),
                        id,
                        s.descriptor.context(),
                        agent,
                        reg.capacity.clone(),
                        Arc::downgrade(&reg),
                        schema,
                        contract,
                    );
                    if let Some(snapshot) = checkpoint {
                        reg.record_checkpoint(root, id, &s.marks, snapshot);
                    }
                    s.residency = Residency::Resident(harness);
                    s.harness_task = Some(harness_task);
                    s.event_task = Some(event_task);
                    s.stored_runtime = StoredRuntime::None;
                    Ok(Arc::clone(&s.marks))
                })
                .await;
            match attached {
                Ok(marks) => {
                    let _ = start.send((0, marks));
                    self.changed();
                    Ok(())
                }
                Err(agent) => {
                    let _ = agent.shutdown().await;
                    Err(Error::other(format!(
                        "subagent {id} was stopped before it started"
                    )))
                }
            }
        })
    }

    #[inline(never)]
    pub(crate) fn harness_turn_finished<'a>(
        self: &'a Arc<Self>,
        root: &'a str,
        id: AgentId,
        result: AgentResult<TurnResult>,
    ) -> RegistryFuture<'a, ()> {
        Box::pin(async move {
            let reg = Arc::clone(self);
            let root_owned = root.to_owned();
            let finished = self
                .with_session(root, id, move |s| {
                    let turn = s.turn.take()?;
                    let settled = turn.revision;
                    let submitted = match turn.stage {
                        TurnStage::Submitted(output) => Some(output),
                        TurnStage::Working | TurnStage::Steering => None,
                    };
                    if matches!(result, Err(NanocodeError::TurnStopped))
                        && submitted.is_none()
                        && !matches!(s.status, AgentStatus::Closing | AgentStatus::Closed)
                    {
                        return Some((s.status.clone(), None, None, false, Arc::clone(&s.marks)));
                    }
                    s.resume_attempts = 0;
                    s.in_flight_calls.clear();
                    s.in_flight_omitted = 0;
                    s.in_flight_progress = durable::OmittedProgress::default();
                    if let Ok(TurnResult {
                        usage: Some(usage), ..
                    }) = &result
                    {
                        s.usage.record(usage);
                    }
                    let follow_up = s.follow_up_output.take();
                    let kept = result.is_ok() && submitted.is_none() && follow_up.is_some();
                    if let Some(output) = &submitted {
                        s.last_output = Some(output.clone());
                    }
                    if !matches!(s.status, AgentStatus::Closing | AgentStatus::Closed) {
                        s.status = match result {
                            Ok(tr) => {
                                let output = submitted.or(follow_up).or_else(|| {
                                    accept_final_message(
                                        &s.output_validator,
                                        &s.output_schema,
                                        &tr.final_message,
                                    )
                                });
                                complete_session(s, output)
                            }
                            Err(NanocodeError::TurnCancelled | NanocodeError::TurnStopped)
                                if submitted.is_none() =>
                            {
                                AgentStatus::Interrupted
                            }
                            Err(e) => match submitted {
                                Some(output) => complete_session(s, Some(output)),
                                None => AgentStatus::Failed {
                                    error: e.to_string(),
                                },
                            },
                        };
                    }
                    let harness = s
                        .harness()
                        .cloned()
                        .filter(|_| reg.begin_pending_checkpoint(&root_owned));
                    let unread = s
                        .completion
                        .revision()
                        .filter(|_| kept && s.settled_revision.is_some())
                        .filter(|_| !mutated(Mutation::KeptRedelivered));
                    let delivered = (s.settled_revision == Some(settled)
                        || (kept && s.settled_revision.is_some()))
                        && s.completion == Completion::None;
                    let wakes = s.status.wakes_parent() && s.descriptor.parent.is_none();
                    let completion = match unread {
                        Some(rev) => wakes.then_some(rev),
                        None => {
                            s.settled_revision = Some(settled);
                            let completion = (wakes && !delivered).then_some(settled);
                            if let Some(rev) = completion {
                                s.settle_completion(rev);
                            }
                            completion
                        }
                    };
                    Some((
                        s.status.clone(),
                        completion,
                        harness,
                        true,
                        Arc::clone(&s.marks),
                    ))
                })
                .await
                .flatten();
            let Some((status, completion, harness, settled, lane)) = finished else {
                return;
            };
            self.enqueue_status(
                root,
                id,
                lane,
                OrderedJob::Settle {
                    status,
                    completion,
                    harness,
                },
            );
            self.changed();
            if !settled {
                return;
            }
            let reg = Arc::clone(self);
            let root = root.to_owned();
            let locks = reg.scope_locks(&root);
            if !locks.evicting.start() {
                return;
            }
            drop(platform::spawn(async move {
                loop {
                    reg.enforce_resident_limit(&root).await;
                    if locks.evicting.finish() {
                        break;
                    }
                }
            }));
        })
    }

    #[inline(never)]
    pub(crate) fn launch_initial_turn<'a>(
        self: &'a Arc<Self>,
        root: &'a str,
        id: AgentId,
        prompt: String,
        capacity: TurnCapacity,
    ) -> RegistryFuture<'a, IoResult<()>> {
        Box::pin(async move {
            let harness = self
                .with_state(root, move |s, r| s.harness_in_scope(r, id))
                .await?;
            harness.start(prompt, capacity).await
        })
    }

    #[inline(never)]
    pub(super) fn wake<'a>(
        self: &'a Arc<Self>,
        root: &'a str,
        id: AgentId,
    ) -> RegistryFuture<'a, ()> {
        Box::pin(async move {
            let asleep = self
                .with_session(root, id, |s| s.hibernated.is_some())
                .await
                .unwrap_or(false);
            if !asleep {
                return;
            }
            if let Err(error) = self
                .rehydrate(root, id, MessagePurpose::Coordinate)
                .instrument(info_span!("subagent.wake", session.root_id = root))
                .await
            {
                warn!(%id, %error, "could not wake a hibernated subagent");
                let failure = format!("agent {id} could not wake: {error}");
                self.settle_hibernated(
                    root,
                    &[id],
                    || NanocodeError::InvalidRequest(failure.clone()),
                    &failure,
                )
                .await;
            }
        })
    }

    #[inline(never)]
    pub(super) fn stop_and_close<'a>(
        &'a self,
        root: String,
        ids: Vec<AgentId>,
        harnesses: Vec<HarnessHandle>,
        detach: bool,
    ) -> RegistryFuture<'a, IoResult<Vec<AgentSummary>>> {
        Box::pin(async move {
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            let deadline = nanocode_platform::now() + AGENT_STOP_TIMEOUT;
            let _closing = self.close_harnesses(harnesses, deadline).await;
            if let Some(reg) = self.shared() {
                reg.settle_hibernated(
                    &root,
                    &ids,
                    || NanocodeError::TurnStopped,
                    "message cancelled because the agent closed",
                )
                .await;
            }
            if self
                .wait_until_inactive(&root, &ids, deadline)
                .await
                .is_err()
            {
                let closing = ids.clone();
                self.with_scope(&root, move |scope| {
                    for id in &closing {
                        if let Some(s) = scope.sessions.get_mut(id) {
                            s.turn = None;
                        }
                    }
                })
                .await;
            }
            let closing = ids.clone();
            let (
                ClosedSessions {
                    summaries,
                    harness_tasks,
                    event_tasks,
                },
                released,
                closed_sessions,
            ) = self
                .with_state(&root, move |state, root| -> IoResult<_> {
                    let closed = state.finish_close(root, &closing)?;
                    let scope = state.scopes.get(root);
                    let released = scope.is_some_and(|s| s.life.released());
                    let sessions = scope
                        .map(|s| {
                            closing
                                .iter()
                                .filter_map(|id| {
                                    s.sessions.get(id).map(|c| c.descriptor.session_id.clone())
                                })
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    Ok((closed, released, sessions))
                })
                .await?;
            for summary in summaries.iter().filter(|_| !released) {
                let update = AgentUpdate::Status {
                    id: summary.agent_id,
                    status: AgentStatus::Closed,
                };
                self.coordinate(&root, &update);
                let _ = send_update(&self.updates, &root, update, detach);
            }
            self.session_handles.update(|handles| {
                for s in &closed_sessions {
                    handles.remove(s);
                }
            });
            self.changed();
            self.wait_for_tasks(harness_tasks, deadline, "subagent harnesses")
                .await?;
            self.wait_for_tasks(event_tasks, deadline, "subagent event streams")
                .await?;
            Ok(summaries)
        })
    }

    #[inline(never)]
    pub(super) fn close_batch<'a>(
        &'a self,
        root: &'a str,
        ids: Vec<AgentId>,
    ) -> RegistryFuture<'a, IoResult<()>> {
        Box::pin(async move {
            if self
                .with_scope(root, |s| s.life.closing())
                .await
                .unwrap_or(false)
            {
                return Ok(());
            }
            let mut errors = Vec::new();
            for id in ids.into_iter().rev() {
                if let Err(e) = self.close(root, id).await {
                    errors.push(format!("subagent {id}: {e}"));
                }
            }
            if self.store_for(root).is_some()
                && let Err(e) = self.persist_durably(root).await
            {
                errors.push(format!("persisting startup cleanup: {e}"));
            }
            if errors.is_empty() {
                Ok(())
            } else {
                Err(Error::other(errors.join("; ")))
            }
        })
    }

    #[inline(never)]
    pub fn close<'a>(
        &'a self,
        session_id: &'a str,
        id: AgentId,
    ) -> RegistryFuture<'a, IoResult<Vec<AgentSummary>>> {
        Box::pin(async move {
            self.await_restored(session_id).await?;
            let warm = self.warm_subtree(session_id, id).await?;
            let session = session_id.to_owned();
            self.in_scope_order(session_id, Footprint::Agent(id), move |reg| {
                Box::pin(async move {
                    let paused = reg.pause_messages(&session).await;
                    let requested = reg
                        .state
                        .call(move |state| state.request_close(&session, id))
                        .await;
                    let CloseRequest {
                        root_session_id: root,
                        ids,
                        harnesses,
                        status_updates,
                    } = match requested {
                        Ok(req) => req,
                        Err(e) => return Staged::Done(Err(e)),
                    };
                    for (id, status, lane) in status_updates {
                        reg.enqueue_status(&root, id, lane, OrderedJob::Status(status));
                    }
                    reg.changed();
                    Staged::Stopping(Box::pin(async move {
                        let _guards = (paused, warm);
                        let summaries = reg
                            .stop_and_close(root.clone(), ids, harnesses, false)
                            .await?;
                        let frozen = reg
                            .with_scope(&root, |s| s.life.frozen())
                            .await
                            .unwrap_or(false);
                        if reg.store_for(&root).is_some() && !frozen {
                            reg.persist_durably(&root).await.map_err(|e| {
                                Error::new(
                                    e.kind(),
                                    format!(
                                        "agent {id} closed, but its closure is not durable yet: {e}"
                                    ),
                                )
                            })?;
                        }
                        Ok(summaries)
                    }))
                })
            })
            .await?
        })
    }

    #[inline(never)]
    pub(crate) fn hibernated<'a>(
        self: &'a Arc<Self>,
        root: &'a str,
        id: AgentId,
        stored: StoredRuntime,
        hibernated: Hibernated,
        lock: Claimed,
    ) -> RegistryFuture<'a, ()> {
        Box::pin(async move {
            let finished = hibernated.call.finished();
            let asleep = self
                .with_session(root, id, move |s| {
                    s.residency = Residency::Evicted;
                    s.stored_runtime = stored;
                    s.hibernated = Some(hibernated);
                    s.hibernations += 1;
                    drop(s.harness_task.take());
                    drop(s.event_task.take());
                    (
                        s.descriptor.session_id.clone(),
                        s.turn.as_ref().is_some_and(|t| t.interrupted),
                    )
                })
                .await;
            let interrupted = asleep.as_ref().is_some_and(|(_, i)| *i);
            if let Some((session_id, _)) = asleep {
                self.session_handles.update(|h| {
                    h.remove(&session_id);
                });
                if let Some(released) = Option::clone(&self.session_released.get()) {
                    released(&session_id);
                }
            }
            drop(lock);
            self.changed();
            let reg = Arc::downgrade(self);
            let root = root.to_owned();
            let capacity = self.capacity.clone();
            drop(platform::spawn(async move {
                if !interrupted {
                    finished.await;
                    let granted = capacity.acquire(Waiter::Resident).await;
                    let Some(reg) = reg.upgrade() else {
                        return;
                    };
                    reg.with_session(&root, id, move |s| {
                        if let Some(h) = s.hibernated.as_mut() {
                            h.capacity = Some(granted);
                        }
                    })
                    .await;
                }
                if let Some(reg) = reg.upgrade() {
                    Box::pin(reg.wake(&root, id)).await;
                }
            }));
        })
    }

    #[inline(never)]
    pub(super) fn evict<'a>(
        &'a self,
        root: &'a str,
        eviction: ResidentEviction,
    ) -> RegistryFuture<'a, bool> {
        Box::pin(async move {
            let ResidentEviction {
                id,
                harness,
                marks,
                _lock,
            } = eviction;
            let snapshot = if self.store_for(root).is_some()
                && self.journal_holds_conversation(root, &marks)
            {
                Ok(None)
            } else {
                harness.snapshot().await.map(Some)
            };
            match snapshot {
                Ok(snapshot) => {
                    let stored = match snapshot {
                        None => None,
                        Some(s)
                            if self.store_for(root).is_some()
                                && self.record_checkpoint(root, id, &marks, s.clone()) =>
                        {
                            None
                        }
                        Some(s) => Some(s),
                    };
                    self.with_session(root, id, move |s| {
                        s.stored_runtime = stored.map_or(StoredRuntime::Journaled, |c| {
                            StoredRuntime::Checkpoint(Box::new(c))
                        });
                    })
                    .await;
                }
                Err(_) => {
                    self.with_session(root, id, move |s| {
                        s.residency = Residency::Resident(harness);
                    })
                    .await;
                    return false;
                }
            }
            self.changed();
            if harness.close().await.is_err() {
                self.harness_closed(root, id).await;
            }
            if let Some((ht, et)) = self
                .with_session(root, id, |s| (s.harness_task.take(), s.event_task.take()))
                .await
            {
                if let Some(t) = ht {
                    let _ = t.await;
                }
                if let Some(t) = et {
                    let _ = t.await;
                }
            }
            true
        })
    }
}

impl SubagentControl {
    pub async fn close_all(&self, root: &str) -> IoResult<()> {
        self.registry.close_all(root).await.map(drop)
    }

    pub async fn deferred_resume(&self, root: &str) -> IoResult<Vec<AgentId>> {
        self.registry.await_restored(root).await?;
        Ok(self
            .registry
            .deferred_resume
            .read(|d| d.get(root).map(|ids| ids.iter().copied().collect()))
            .unwrap_or_default())
    }

    pub async fn resume_restored(&self, root: &str) -> IoResult<Resumed> {
        self.registry.await_restored(root).await?;
        let ids: Vec<_> = self
            .registry
            .deferred_resume
            .update(|d| d.remove(root))
            .map(|ids| ids.into_iter().collect())
            .unwrap_or_default();
        let work = self.registry.take_deferred_work(root);
        let results = if ids.is_empty() {
            Vec::new()
        } else {
            self.registry.pending_resume.update(|p| {
                p.entry(root.to_owned())
                    .or_default()
                    .extend(ids.iter().copied());
            });
            self.registry.changed();
            self.registry.resume_interrupted(root).await
        };
        if let Some(work) = work {
            self.registry.start_restored_work(root, work).await;
        }
        Ok(results)
    }

    pub async fn discard_restored(&self, root: &str) -> IoResult<()> {
        self.registry.await_restored(root).await?;
        let mut ids: BTreeSet<AgentId> = self
            .registry
            .deferred_resume
            .update(|d| d.remove(root))
            .map(|ids| ids.into_iter().collect())
            .unwrap_or_default();
        let messages = match self.registry.take_deferred_work(root) {
            Some(work) => {
                ids.extend(work.unstarted);
                ids.extend(work.messages.iter().map(|m| m.to));
                work.messages
            }
            None => Vec::new(),
        };
        let closed = if ids.is_empty() {
            Ok(())
        } else {
            self.registry
                .close_batch(root, ids.into_iter().collect())
                .await
        };
        for message in messages {
            self.registry
                .message_failed(
                    root,
                    message.id,
                    format!(
                        "message {} was discarded with restored agent {}",
                        message.id, message.to
                    ),
                )
                .await;
        }
        closed
    }

    pub async fn cancel_all(&self, root: &str) {
        self.registry.cancel_all(root).await;
    }
}
