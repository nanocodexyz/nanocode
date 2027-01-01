use super::*;

fn parse_scope(payload: &str) -> IoResult<durable::PersistedScope> {
    let scope: durable::PersistedScope = serde_json::from_str(payload)
        .map_err(|e| Error::other(format!("invalid subagent journal: {e}")))?;
    if !(durable::MIN_JOURNAL_VERSION..=durable::JOURNAL_VERSION).contains(&scope.version) {
        return Err(Error::other(format!(
            "unsupported subagent journal version {}",
            scope.version
        )));
    }
    Ok(scope)
}

async fn load_scope_agents(
    store: &dyn SubagentStore,
    root: &str,
    mut records: Vec<(AgentId, Arc<str>)>,
    pages: Option<durable::AgentPages>,
    mut agents: Vec<durable::PersistedAgent>,
    leaves: Option<durable::AgentPages>,
    delta_agents: Vec<(AgentId, Arc<str>, durable::Changed)>,
    written: &mut durable::JournalCache,
) -> IoResult<(
    Vec<durable::PersistedAgent>,
    Vec<(u64, durable::ColdLeaf, Vec<durable::AgentStub>)>,
)> {
    if let Some(pages) = pages {
        records.extend(pages.agent_records(store, root).await?);
    }
    agents.extend(durable::load_agents(store, root, records).await?);
    let leaves = durable::load_leaves(store, root, leaves, delta_agents, written).await?;
    agents.extend(leaves.agents);
    agents.sort_by_key(|a| a.descriptor.id);
    Ok((agents, leaves.cold))
}

pub async fn resumable_sessions(
    journal: &nanocode_agent_core::backend::ChildJournal,
    root: &str,
) -> IoResult<Vec<String>> {
    let store = durable::JournalStore(journal.store());
    let Some(payload) = store.load(root).await? else {
        return Ok(Vec::new());
    };
    let scope = parse_scope(&payload)?;
    drop(payload);
    let mut written = durable::JournalCache::default().written_as(scope.version);
    let deltas = durable::load_deltas(&store, root, scope.deltas, &mut written).await?;
    let (agents, _) = load_scope_agents(
        &store,
        root,
        scope.agent_records,
        scope.agent_pages,
        scope.agents,
        scope.agent_leaves,
        deltas.agents,
        &mut written,
    )
    .await?;
    let lineages = durable::journaled_lineages(root, &agents);
    let mut sessions = Vec::new();
    for (agent, lineage) in agents.into_iter().zip(lineages) {
        let checkpoint = agent.snapshot(&lineage)?;
        let (session, resume, _) = durable::restored_session(agent, checkpoint)?;
        if resume {
            sessions.push(session.descriptor.session_id);
        }
    }
    Ok(sessions)
}

fn remembered(id: AgentId, session: &ChildSession) -> Vec<((String, AgentId), WaitReport)> {
    if !mutated(Mutation::RestoreRemembersWaits) {
        return Vec::new();
    }
    session
        .waited
        .iter()
        .map(|w| ((w.session.clone(), id), WaitReport::Wait(w.mark, None)))
        .collect()
}

impl Registry {
    #[inline(never)]
    pub(super) fn restore_missing<'a>(
        self: &'a Arc<Self>,
        root: &'a str,
        missing: &'a mut Vec<MissingRuntime>,
    ) -> RegistryFuture<'a, IoResult<()>> {
        Box::pin(async move {
            while let Some((
                id,
                parent_id,
                parent_session,
                snapshot,
                host_context,
                schema,
                task,
                budget,
                conversation,
            )) = missing.pop()
            {
                let snapshot = match snapshot {
                    Some(s) => s,
                    None => self.journal_snapshot(root, id).await?,
                };
                let parent = self.session_handle(&parent_session).ok_or_else(|| {
                    Error::other("subagent parent runtime is unavailable for rehydration")
                })?;
                let contract = OutputContract::compile(&schema)?;
                let snapshot_conversation = snapshot.has_conversation();
                let context = AgentContext {
                    model: snapshot.model(),
                    thinking: snapshot.thinking(),
                    reasoning_mode: snapshot.reasoning_mode(),
                };
                let (agent, events) = parent
                    .restore_runtime(snapshot, host_context)
                    .await
                    .map_err(Error::other)?;
                let restored_conv = snapshot_conversation
                    && agent
                        .checkpoint()
                        .await
                        .map_or(true, |cp| cp.has_conversation());
                let needs_assignment = !restored_conv && !conversation;
                let (start, ready) = oneshot::channel();
                let event_task = forward_events(
                    root.to_owned(),
                    id,
                    parent_id,
                    events,
                    ready,
                    Arc::downgrade(self),
                    self.updates.clone(),
                );
                let (harness, task) = harness::spawn(
                    root.to_owned(),
                    id,
                    Some(context.clone()),
                    agent,
                    self.capacity.clone(),
                    Arc::downgrade(self),
                    contract.schema,
                    harness::Contract::Pending {
                        assignment: needs_assignment
                            .then(|| crate::model::agent_prompt(id, &task, budget)),
                    },
                );
                let resident = harness.clone();
                let installed = self
                    .with_state(root, move |state, root| {
                        let s = state
                            .scopes
                            .get_mut(root)
                            .expect("locked scope")
                            .sessions
                            .get_mut(&id)
                            .expect("retained child");
                        if matches!(s.status, AgentStatus::Closing | AgentStatus::Closed) {
                            return None;
                        }
                        s.descriptor.model = Some(context.model);
                        s.descriptor.thinking = Some(context.thinking);
                        s.descriptor.reasoning_mode = context.reasoning_mode;
                        s.residency = Residency::Resident(resident);
                        s.harness_task = Some(task);
                        s.event_task = Some(event_task);
                        Some((
                            std::mem::take(&mut s.announce).then(|| {
                                let mut d = s.descriptor.clone();
                                d.task = s.binding_task.clone();
                                d
                            }),
                            s.hibernated.take(),
                            s.hibernations,
                            s.turn.as_ref().is_some_and(|t| t.interrupted),
                            Arc::clone(&s.marks),
                        ))
                    })
                    .await;
                let Some((announce, hibernated, hibernations, interrupted, marks)) = installed
                else {
                    drop(start);
                    if let Err(error) = harness.close().await {
                        debug!(%id, %error, "a restored subagent that began closing did not shut down");
                    }
                    return Ok(());
                };
                if let Some(descriptor) = announce {
                    self.send(root, AgentUpdate::Added(descriptor));
                }
                let _ = start.send((hibernations, marks));
                if let Some(mut hibernated) = hibernated {
                    let cap = hibernated
                        .capacity
                        .take()
                        .unwrap_or_else(|| self.capacity.overdraw());
                    harness.resume(hibernated, cap, interrupted).await?;
                }
            }
            Ok(())
        })
    }

    #[inline(never)]
    pub(super) fn rehydrate<'a>(
        self: &'a Arc<Self>,
        session_id: &'a str,
        to: AgentId,
        purpose: MessagePurpose,
    ) -> RegistryFuture<'a, IoResult<Claimed>> {
        Box::pin(async move {
            let _warm = self.warm(&self.root_of(session_id), vec![to]).await?;
            if let Some((root, lane)) = self
                .with_state(session_id, move |s, sess| s.release_unstarted(sess, to))
                .await
            {
                self.enqueue_status(&root, to, lane, OrderedJob::Status(AgentStatus::Pending));
                let turn = self.capacity.acquire(Waiter::Spawn).await;
                Box::pin(crate::tools::start_unstarted(self, &root, to, turn)).await;
            }
            let root = self
                .with_state(session_id, move |state, session_id| -> IoResult<_> {
                    let root = state.root_session_id(session_id).to_owned();
                    let scope = state
                        .scopes
                        .get(&root)
                        .ok_or_else(|| Error::other(format!("unknown agent_id {to}")))?;
                    if scope.topology.agent_for_session(session_id) == Some(to) {
                        return Err(Error::other("agents cannot message themselves"));
                    }
                    if purpose == MessagePurpose::Delegate {
                        scope.topology.authorize(session_id, to)?;
                    }
                    scope
                        .sessions
                        .get(&to)
                        .ok_or_else(|| Error::other(format!("unknown agent_id {to}")))?;
                    Ok(root)
                })
                .await?;
            let hibernates = self.hibernates();
            let (mut missing, claimed) = loop {
                let mailbox = self.state.clone();
                let claimed = self
                    .with_state(&root, move |state, scoped| -> IoResult<_> {
                        let scope = state
                            .scopes
                            .get_mut(scoped)
                            .ok_or_else(|| Error::other(format!("unknown agent_id {to}")))?;
                        let missing = Self::missing_runtimes(scope, scoped, to)?;
                        let parents = std::iter::successors(
                            scope.sessions.get(&to).and_then(|s| s.descriptor.parent),
                            |id| scope.sessions.get(id).and_then(|s| s.descriptor.parent),
                        )
                        .filter(|_| hibernates);
                        let mut wants: BTreeMap<_, _> =
                            parents.chain([to]).map(|id| (id, ClaimKind::Pin)).collect();
                        let kind = if mutated(Mutation::RestoreSharesClaim) {
                            ClaimKind::Pin
                        } else {
                            ClaimKind::Move
                        };
                        wants.extend(missing.iter().map(|(id, ..)| (*id, kind)));
                        Ok(match scope.claim(wants) {
                            Some(held) => Ok((
                                missing,
                                Claimed {
                                    state: mailbox,
                                    root: scoped.to_owned(),
                                    held,
                                },
                            )),
                            None => Err(scope.residency.subscribe()),
                        })
                    })
                    .await?;
                match claimed {
                    Ok(claimed) => break claimed,
                    Err(mut released) => released
                        .changed()
                        .await
                        .map_err(|_| Error::other("subagent scope disappeared"))?,
                }
            };
            self.restore_missing(&root, &mut missing).await?;
            Ok(claimed.pin(to))
        })
    }

    #[inline(never)]
    pub(super) fn restore_inner<'a>(
        self: &'a Arc<Self>,
        root: &'a str,
    ) -> RegistryFuture<'a, IoResult<RestoreReport>> {
        Box::pin(async move {
            let store = self
                .store_for(root)
                .ok_or_else(|| Error::other("no subagent store is installed"))?;
            if let Some(last) = self
                .board_agents(root)
                .await?
                .and_then(|b| b.last_key_value().map(|(id, _)| *id))
            {
                self.with_state(root, move |s, r| s.scope_mut(r).topology.reserve_past(last))
                    .await;
            }
            let Some(payload) = store.load(root).await? else {
                return Ok(RestoreReport::default());
            };
            let journal = parse_scope(&payload)?;
            drop(payload);
            let folds_all = !journal.agents.is_empty()
                || !journal.agent_records.is_empty()
                || journal.agent_pages.is_some()
                || (journal.version <= durable::FIELDS_JOURNAL_VERSION
                    && self.journal_version.load(Ordering::Relaxed)
                        > durable::FIELDS_JOURNAL_VERSION);
            let mut written = durable::JournalCache::default().written_as(journal.version);
            let deltas =
                durable::load_deltas(store.as_ref(), root, journal.deltas, &mut written).await?;
            let messages = journal
                .messages
                .hydrate(store.as_ref(), root, deltas.messages, &mut written)
                .await?;
            let (mut agents, cold) = load_scope_agents(
                store.as_ref(),
                root,
                journal.agent_records,
                journal.agent_pages,
                journal.agents,
                journal.agent_leaves,
                deltas.agents,
                &mut written,
            )
            .await?;
            let mut written = written.stored(folds_all);
            let spawning_turns: HashSet<_> = agents
                .iter()
                .filter_map(durable::PersistedAgent::unmarked_spawning_turn)
                .map(str::to_owned)
                .collect();
            if !spawning_turns.is_empty() {
                let cancelled = store
                    .cancelled_turns(root, spawning_turns.into_iter().collect())
                    .await
                    .map_err(|e| {
                        Error::new(
                            e.kind(),
                            format!("could not read the root's cancelled turns: {e}"),
                        )
                    })?;
                for agent in &mut agents {
                    if agent
                        .unmarked_spawning_turn()
                        .is_some_and(|t| cancelled.iter().any(|c| c == t))
                    {
                        agent.cancelled_revision = Some(agent.next_instruction_revision);
                    }
                }
            }
            let lazy = journal.version >= durable::LAZY_CHECKPOINT_VERSION;
            let mut stored = HashMap::new();
            for agent in &mut agents {
                if lazy {
                    if let Some(key) = &agent.checkpoint_ref {
                        stored.insert(
                            agent.descriptor.id,
                            durable::JournalCheckpoint::stored(key.clone(), None),
                        );
                    }
                } else if let Some(cp) = agent.hydrate(store.as_ref(), root).await? {
                    stored.insert(agent.descriptor.id, cp);
                }
            }
            let reg = self.shared();
            let records_sessions = store.records_sessions();
            let (report, restored_sessions, waited, written) = self
                .with_state(root, move |state, root| -> IoResult<_> {
                    if state
                        .scopes
                        .get(root)
                        .is_some_and(|s| !s.sessions.is_empty() || !s.cold.is_empty())
                    {
                        return Err(Error::other(
                            "subagent scope already has live children and cannot be restored",
                        ));
                    }
                    let mut report = RestoreReport::default();
                    let mut waited = Vec::new();
                    let mut checkpoints = Vec::new();
                    let lineages = durable::journaled_lineages(root, &agents);
                    let mut restored_sessions = Vec::with_capacity(agents.len());
                    let mut stubs = cold.iter().flat_map(|(_, _, s)| s).peekable();
                    for (agent, lineage) in agents.into_iter().zip(lineages) {
                        let id = agent.descriptor.id;
                        while let Some(stub) = stubs.next_if(|s| s.id < id) {
                            state.insert_cold(root, stub)?;
                            restored_sessions.push(stub.session.clone());
                            report.restored += 1;
                        }
                        let checkpoint = agent.snapshot(&lineage)?;
                        let (session, resume, lost) = durable::restored_session(agent, checkpoint)?;
                        if session.conversation
                            && reg.as_ref().is_some_and(|r| !r.records_sessions(root))
                        {
                            session.marks.captured.store(true, Ordering::Release);
                        }
                        if session.completion.revision().is_some()
                            && session.status.wakes_parent()
                            && !resume
                        {
                            report.completed.push(id);
                        }
                        match (stored.remove(&id), session.stored_runtime.checkpoint()) {
                            (Some(cp), _) => checkpoints.push((id, cp)),
                            (None, Some(snap)) => {
                                let cp = durable::JournalCheckpoint::encode(
                                    snap.clone(),
                                    records_sessions,
                                )?;
                                if let Some(r) = &reg {
                                    r.insert_checkpoint(root, id, cp);
                                }
                            }
                            (None, None) => {}
                        }
                        restored_sessions.push(session.descriptor.session_id.clone());
                        waited.extend(remembered(id, &session));
                        if matches!(session.stored_runtime, StoredRuntime::Unstarted(_)) {
                            report.unstarted.push(id);
                        }
                        let generation = state.insert_restored(root, session, !resume)?;
                        if let Some(w) = &mut written
                            && !resume
                        {
                            w.restored(id, generation);
                        }
                        report.restored += 1;
                        if resume {
                            report.interrupted.push(id);
                        }
                        if lost {
                            report.unrecoverable.push(id);
                        }
                    }
                    for stub in stubs {
                        state.insert_cold(root, stub)?;
                        restored_sessions.push(stub.session.clone());
                        report.restored += 1;
                    }
                    let scope = state.scope_mut(root);
                    scope.messages = messages;
                    for (leaf, stored, stubs) in &cold {
                        if let Some(pending) = &stored.pending {
                            report.unstarted.extend(pending.unstarted.iter().copied());
                        }
                        scope.insert_cold_leaf(*leaf, stored.clone(), stubs);
                    }
                    report.unstarted.sort_unstable();
                    if let Some(r) = &reg {
                        r.checkpoints.update(|all| {
                            for (id, cp) in &checkpoints {
                                all.insert((root.to_owned(), *id), cp.clone());
                            }
                        });
                        if written.is_none() {
                            r.checkpoint_changes.update(|c| {
                                c.entry(root.to_owned())
                                    .or_default()
                                    .extend(checkpoints.iter().map(|(id, _)| *id));
                            });
                        }
                    }
                    Ok((report, restored_sessions, waited, written))
                })
                .await?;
            if let Some(written) = written {
                self.send_journal(root, Some(JournalRequest::Stored(Box::new(written))));
            }
            self.roots.update(|roots| {
                for s in &restored_sessions {
                    roots.insert(s.clone(), root.to_owned());
                }
            });
            if !waited.is_empty() {
                self.wait_reported
                    .update(|r| r.extend(waited.iter().cloned()));
            }
            if !report.interrupted.is_empty() || !report.completed.is_empty() {
                self.save_scope(root).await.map_err(|e| {
                    Error::new(
                        e.kind(),
                        format!("could not record subagent resume attempts: {e}"),
                    )
                })?;
            }
            let target = if self.manual_resume.load(Ordering::SeqCst) {
                &self.deferred_resume
            } else {
                &self.pending_resume
            };
            target.update(|m| {
                m.insert(
                    root.to_owned(),
                    report.interrupted.iter().copied().collect(),
                );
            });
            self.changed();
            Ok(report)
        })
    }

    #[inline(never)]
    pub(crate) fn warm<'a>(
        &'a self,
        root: &'a str,
        ids: Vec<AgentId>,
    ) -> RegistryFuture<'a, IoResult<Option<Warm>>> {
        Box::pin(async move {
            let Some(store) = self.store_for(root) else {
                return Ok(None);
            };
            let (leaves, cold) = self
                .with_scope(root, move |scope| {
                    let leaves = scope.warming(&ids);
                    for leaf in &leaves {
                        *scope.pins.entry(*leaf).or_default() += 1;
                    }
                    let cold = leaves.iter().any(|l| scope.cold.contains_key(l));
                    (leaves.into_iter().collect::<Vec<_>>(), cold)
                })
                .await
                .unwrap_or_default();
            if leaves.is_empty() {
                return Ok(None);
            }
            let warm = Warm {
                state: self.state.clone(),
                registry: self.this.get().cloned().unwrap_or_default(),
                root: root.to_owned(),
                leaves,
            };
            if cold {
                self.thaw(root, store.as_ref(), &warm.leaves)
                    .instrument(info_span!(
                        "subagent.warm",
                        session.root_id = root,
                        leaf.count = warm.leaves.len()
                    ))
                    .await?;
            }
            Ok(Some(warm))
        })
    }

    #[inline(never)]
    fn thaw<'a>(
        &'a self,
        root: &'a str,
        store: &'a dyn SubagentStore,
        leaves: &'a [u64],
    ) -> RegistryFuture<'a, IoResult<()>> {
        Box::pin(async move {
            let locks = self.scope_locks(root);
            loop {
                let mut thawed = locks.thawed.subscribe();
                let wanted = leaves.to_vec();
                let (cold, others) = self
                    .with_scope(root, move |scope| {
                        let (mut others, mut cold) = (false, Vec::new());
                        for leaf in wanted {
                            let Some(key) = scope.cold.get(&leaf).map(|c| Arc::clone(&c.key))
                            else {
                                continue;
                            };
                            if scope.thawing.insert(leaf) {
                                cold.push((leaf, key));
                            } else {
                                others = true;
                            }
                        }
                        (cold, others)
                    })
                    .await
                    .unwrap_or_default();
                if !cold.is_empty() {
                    let claim = Thawing {
                        state: self.state.clone(),
                        root: root.to_owned(),
                        leaves: cold.iter().map(|(l, _)| *l).collect(),
                        thawed: locks.thawed.clone(),
                    };
                    self.thaw_claimed(root, store, cold).await?;
                    drop(claim);
                } else if others {
                    thawed
                        .changed()
                        .await
                        .expect("the scope's locks keep its thaw sender");
                }
                if !others {
                    return Ok(());
                }
            }
        })
    }

    fn thaw_claimed<'a>(
        &'a self,
        root: &'a str,
        store: &'a dyn SubagentStore,
        cold: Vec<(u64, Arc<str>)>,
    ) -> RegistryFuture<'a, IoResult<()>> {
        Box::pin(async move {
            let thawed: Vec<_> = cold.iter().map(|(l, _)| *l).collect();
            let agents = durable::load_cold(store, root, cold).await?;
            let mut sessions = Vec::with_capacity(agents.len());
            let mut checkpoints = Vec::new();
            for (agent, cached) in agents {
                let id = agent.descriptor.id;
                if let Some(key) = &agent.checkpoint_ref {
                    checkpoints.push((id, durable::JournalCheckpoint::stored(key.clone(), None)));
                }
                let (session, _, _) = durable::restored_session(agent, None)?;
                if session.conversation && !store.records_sessions() {
                    session.marks.captured.store(true, Ordering::Release);
                }
                sessions.push((id, session, cached));
            }
            let warmed = self
                .with_state(root, move |state, root| {
                    let last_used = state.next_access();
                    let Some(scope) = state.scopes.get_mut(root) else {
                        return Vec::new();
                    };
                    for leaf in &thawed {
                        scope.remove_cold_leaf(*leaf);
                    }
                    sessions
                        .into_iter()
                        .map(|(id, mut s, cached)| {
                            s.last_used = last_used;
                            (id, cached.at(scope.sessions.insert_stored(id, s)))
                        })
                        .collect()
                })
                .await;
            if !checkpoints.is_empty() {
                self.checkpoints.update(|stored| {
                    for (id, cp) in &checkpoints {
                        stored.insert((root.to_owned(), *id), cp.clone());
                    }
                });
            }
            self.send_journal(root, Some(JournalRequest::Warmed(warmed)));
            Ok(())
        })
    }

    #[inline(never)]
    pub(crate) fn await_restored<'a>(
        &'a self,
        session_id: &'a str,
    ) -> RegistryFuture<'a, IoResult<()>> {
        self.start_restore(session_id);
        Box::pin(async move {
            let root = self.root_of(session_id);
            if let Some(mut gate) = self.claims.read(|c| c.restored.get(&root).cloned()) {
                let outcome = gate
                    .wait_for(|o| {
                        matches!(o, RestorationState::Ready | RestorationState::Failed(_))
                    })
                    .await
                    .map_err(|_| {
                        Error::other("subagent journal restoration ended without an outcome")
                    })?
                    .clone();
                if let RestorationState::Failed(error) = outcome {
                    return Err(Error::other(error));
                }
            }
            Ok(())
        })
    }
}
