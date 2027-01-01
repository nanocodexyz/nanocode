use super::*;

fn refused_input(error: &NanocodeError) -> bool {
    match error {
        NanocodeError::InvalidRequest(_) => true,
        NanocodeError::ExecutionPolicy { source, .. } => {
            source
                .downcast_ref::<NanocodeError>()
                .is_some_and(refused_input)
                || matches!(
                    source.downcast_ref::<nanocode_durability_core::Error>(),
                    Some(nanocode_durability_core::Error::OperationConflict { .. })
                )
        }
        NanocodeError::Shutdown(source) => refused_input(source),
        _ => false,
    }
}

type CompletionGroup = Vec<(AgentId, u64, AgentStatus, String, u32)>;

impl Registry {
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn deliver_message_with<'a>(
        self: &'a Arc<Self>,
        session_id: &'a str,
        call_id: Option<&'a str>,
        to: AgentId,
        priority: MessagePriority,
        purpose: MessagePurpose,
        in_reply_to: Option<MessageId>,
        body: String,
        user: bool,
        minted: Option<MessageId>,
    ) -> RegistryFuture<'a, IoResult<MessageReceipt>> {
        Box::pin(async move {
            let target = self.rehydrate(session_id, to, purpose).await?;
            let session = session_id.to_owned();
            let call = call_id.map(str::to_owned);
            let (prepared, delivery) = self
                .when_messages_flow(session_id, move |state| -> IoResult<_> {
                    let prepared = state.prepare_message(
                        &session,
                        to,
                        priority,
                        purpose,
                        in_reply_to,
                        body,
                        user,
                        minted,
                    )?;
                    let delivery = prepared
                        .harness
                        .enqueue_delivery(prepared.message.clone())?;
                    state.commit_message(&prepared.root_session_id, prepared.message.clone())?;
                    if let Some(call) = &call {
                        state.record_sent(
                            &prepared.root_session_id,
                            &session,
                            call,
                            prepared.message.id,
                        );
                    }
                    Ok((prepared, delivery))
                })
                .await??;
            if let Some(call) = call_id {
                self.facts_sent(
                    &prepared.root_session_id,
                    prepared.message.id,
                    session_id,
                    call,
                );
            }
            drop(target);
            let reg = Arc::clone(self);
            platform::spawn(
                async move { reg.settle_delivery(prepared, delivery).await }.in_current_span(),
            )
            .await
            .map_err(|e| Error::other(e.to_string()))?
        })
    }

    #[inline(never)]
    pub(super) fn observe_completions<'a>(
        self: &'a Arc<Self>,
        root: &'a str,
        ids: &'a [AgentId],
        returned: &'a [(AgentId, u64)],
        call_id: &'a str,
        receipt: Option<Arc<ResultReceipt>>,
    ) -> RegistryFuture<'a, Option<Arc<dyn ToolReceipt>>> {
        Box::pin(async move {
            let Some(parent) = Option::clone(&self.parent_resolver.get()).and_then(|r| r(root))
            else {
                self.acknowledge_observed(root, ids).await;
                return None;
            };
            let wanted = ids.to_vec();
            let pending = self
                .with_scope(root, move |scope| {
                    wanted
                        .iter()
                        .filter_map(|id| {
                            let s = scope.sessions.get(id)?;
                            let rev = s.completion.revision()?;
                            s.status.wakes_parent().then_some((*id, rev))
                        })
                        .collect::<Vec<_>>()
                })
                .await?;
            let (claimed, routed) = self.completion_routes.update(|routes| {
                let (mut claimed, mut routed) = (Vec::new(), Vec::new());
                for &(id, rev) in &pending {
                    let key = (root.to_owned(), id);
                    match routes.get(&key) {
                        None => {
                            routes.insert(key, rev);
                            claimed.push((id, rev));
                        }
                        Some(&held) if held == rev => routed.push(key),
                        Some(_) => {}
                    }
                }
                (claimed, routed)
            });
            let observing_wait = receipt.is_some();
            let receipt = receipt
                .unwrap_or_else(|| Arc::new(ResultReceipt::new(WaitCall::direct(call_id), None)));
            let joined = self.result_readers.read(|all| {
                routed
                    .iter()
                    .filter_map(|key| all.get(key))
                    .map(|r| r.update(|r| r.push(Arc::clone(&receipt.reader))))
                    .count()
            });
            if claimed.is_empty() {
                return (joined > 0 || observing_wait).then_some(receipt as Arc<dyn ToolReceipt>);
            }
            let watched: Vec<_> = claimed
                .into_iter()
                .map(|c| (c, parent.subscribe()))
                .collect();
            let running = self.running_roots.read(|r| r.contains(root));
            let admitted = !running
                && observing_wait
                && !mutated(Mutation::WaitNeedsRootWatch)
                && !parent.turn_controls().is_empty();
            for ((id, rev), events) in watched {
                let key = (root.to_owned(), id);
                let readers: Readers = Arc::new(Atom::new(vec![Arc::clone(&receipt.reader)]));
                let held = admitted
                    && (returned.contains(&(id, rev))
                        || mutated(Mutation::WaitIgnoresReturnedRevision));
                if !held || mutated(Mutation::WaitSharesAdmittedClaim) {
                    self.result_readers.update(|all| {
                        all.insert(key.clone(), Arc::clone(&readers));
                    });
                }
                let reg = Arc::downgrade(self);
                let parent = parent.downgrade();
                let origin = receipt.origin_turn.clone();
                drop(platform::spawn(async move {
                    let outcome = if running {
                        NoticeOutcome::of_tool_output(events, &readers, Carriage::Watched).await
                    } else if held {
                        NoticeOutcome::of_admitted(events, &readers, &parent, origin).await
                    } else {
                        NoticeOutcome::Undelivered
                    };
                    let Some(reg) = reg.upgrade() else {
                        return;
                    };
                    reg.result_readers.update(|all| {
                        if all.get(&key).is_some_and(|c| Arc::ptr_eq(c, &readers)) {
                            all.remove(&key);
                        }
                    });
                    reg.settle_notice(&key.0, id, rev, outcome, &parent).await;
                }));
            }
            Some(receipt)
        })
    }

    #[inline(never)]
    pub(super) fn publish_message_state<'a>(
        &'a self,
        root: &'a str,
        message_id: MessageId,
        delivery: MessageDeliveryState,
    ) -> RegistryFuture<'a, ()> {
        Box::pin(async move {
            let Some(reg) = self.shared() else {
                return;
            };
            self.with_state(root, move |state, root| {
                let Some(thread) = state.thread_for_message(root, message_id) else {
                    return;
                };
                reg.send(
                    root,
                    AgentUpdate::Message(AgentMessageUpdate {
                        message_id,
                        thread,
                        delivery,
                    }),
                );
                reg.changed();
                state.mark_message_terminal(root, message_id);
            })
            .await;
        })
    }

    #[inline(never)]
    pub(super) fn dispatch_parent<'a>(
        self: &'a Arc<Self>,
        parent: &'a Agent,
        root: &'a str,
        id: AgentId,
        revision: u64,
    ) -> RegistryFuture<'a, IoResult<Routed>> {
        Box::pin(async move {
            if parent.session_id() != root {
                return Err(Error::other(
                    "subagent completion parent is not the root session",
                ));
            }
            let _warm = self.warm(root, vec![id]).await?;
            if self.route_claimed(root, id, revision) {
                return Ok(Routed::Skipped);
            }
            let Some((_, _, _, parked)) = self.peek_completion(root, id, revision).await else {
                return Ok(Routed::Skipped);
            };
            if parked || self.park_completion(root, id, revision, false).await {
                self.watch_root(root, parent);
                if !parked && self.store_for(root).is_some() {
                    self.persist_durably(root).await?;
                }
                return Ok(Routed::Skipped);
            }
            if self.store_for(root).is_some()
                && let Err(error) = self.persist_durably(root).await
            {
                self.retry_completion(root, id, revision);
                return Err(error);
            }
            if !self.claim_route(root, id, revision) {
                return Ok(Routed::Skipped);
            }
            let Some((status, session_id, attempt, _)) =
                self.peek_completion(root, id, revision).await
            else {
                self.release_route(root, id, revision);
                return Ok(Routed::Skipped);
            };
            self.send_completion_group(
                parent,
                root,
                vec![(id, revision, status, session_id, attempt)],
            )
            .await
        })
    }

    #[inline(never)]
    pub(super) fn dispatch_parent_batch<'a>(
        self: &'a Arc<Self>,
        parent: &'a Agent,
        root: &'a str,
        mut completions: Vec<(AgentId, u64)>,
    ) -> RegistryFuture<'a, IoResult<Vec<Arc<Signal>>>> {
        Box::pin(async move {
            completions.sort_unstable_by(|l, r| l.0.cmp(&r.0).then(r.1.cmp(&l.1)));
            completions.dedup_by_key(|(id, _)| *id);
            if let [(id, revision)] = completions[..] {
                return self
                    .dispatch_parent(parent, root, id, revision)
                    .await
                    .map(|routed| match routed {
                        Routed::Steered(injected) => vec![injected],
                        Routed::Skipped | Routed::Started => Vec::new(),
                    });
            }
            let _warm = self
                .warm(root, completions.iter().map(|(id, _)| *id).collect())
                .await?;
            let mut ready = Vec::new();
            let mut parked_any = false;
            for (id, rev) in completions {
                if self.route_claimed(root, id, rev) {
                    continue;
                }
                let Some((_, _, _, parked)) = self.peek_completion(root, id, rev).await else {
                    continue;
                };
                if parked || self.park_completion(root, id, rev, false).await {
                    self.watch_root(root, parent);
                    parked_any |= !parked;
                    continue;
                }
                ready.push((id, rev));
            }
            if self.store_for(root).is_some()
                && (parked_any || !ready.is_empty())
                && let Err(error) = self.persist_durably(root).await
            {
                for &(id, rev) in &ready {
                    self.retry_completion(root, id, rev);
                }
                return Err(error);
            }
            let mut groups = Vec::<(Option<Arc<str>>, CompletionGroup)>::new();
            for (id, rev) in ready {
                let Some((status, session_id, attempt, _)) =
                    self.peek_completion(root, id, rev).await
                else {
                    continue;
                };
                let req_id = completion_request_id(&session_id, rev, attempt);
                let held = match parent.unfinished_request(&req_id).await {
                    Ok(false) => matches!(
                        parent
                            .steer_receipt(req_id, completion_continuation_prompt(id, &status))
                            .await,
                        Ok(SteerReceiptStatus::Accepted | SteerReceiptStatus::Different)
                    ),
                    _ => true,
                };
                let item = (id, rev, status, session_id, attempt);
                if held {
                    groups.push((None, vec![item]));
                    continue;
                }
                let ctx = self.host_context(root, id).await;
                match groups.iter_mut().find(|(c, _)| *c == ctx) {
                    Some((_, group)) => group.push(item),
                    None => groups.push((ctx, vec![item])),
                }
            }
            let mut steered = Vec::new();
            for (_, group) in groups {
                let mut claimed = Vec::with_capacity(group.len());
                for item in group {
                    if !self.claim_route(root, item.0, item.1) {
                        continue;
                    }
                    if self.peek_completion(root, item.0, item.1).await.is_none() {
                        self.release_route(root, item.0, item.1);
                        continue;
                    }
                    claimed.push(item);
                }
                if claimed.is_empty() {
                    continue;
                }
                match self.send_completion_group(parent, root, claimed).await {
                    Ok(Routed::Steered(injected)) => steered.push(injected),
                    Ok(Routed::Started | Routed::Skipped) => {}
                    Err(error) => {
                        warn!(%error, "subagent completions did not continue their parent")
                    }
                }
            }
            Ok(steered)
        })
    }

    async fn send_completion_group(
        self: &Arc<Self>,
        parent: &Agent,
        root: &str,
        group: CompletionGroup,
    ) -> IoResult<Routed> {
        let Some((_, first_rev, _, first_sess, _)) = group.first() else {
            return Ok(Routed::Skipped);
        };
        let (request_id, prompt) = if let [(id, rev, status, session_id, attempt)] = &group[..] {
            (
                completion_request_id(session_id, *rev, *attempt),
                completion_continuation_prompt(*id, status),
            )
        } else {
            let members = group
                .iter()
                .map(|(_, rev, _, sess, att)| format!("{sess}:{rev}:{att}"))
                .collect::<Vec<_>>()
                .join("\n");
            let list: Vec<_> = group.iter().map(|(id, _, s, _, _)| (*id, s)).collect();
            (
                format!(
                    "{}{first_sess}:{first_rev}:batch-{}",
                    crate::COMPLETION_REQUEST_PREFIX,
                    durable::checkpoint_key(&members)
                ),
                completion_batch_prompt(&list),
            )
        };
        let (steered, injected) = self.watch_steer(root, parent, &request_id, &prompt);
        match parent
            .route_prompt_request(
                nanocode_agent_core::PromptRequest::new(prompt.clone())
                    .request_id(request_id.clone()),
            )
            .await
        {
            Ok(route) => {
                for (id, rev, status, _, _) in &group {
                    let key = (root.to_owned(), *id);
                    self.report_notice(key.clone(), wait_mark(status, *rev));
                    self.completion_routes.update(|r| {
                        r.insert(key.clone(), *rev);
                    });
                }
                let routed = match route {
                    PromptRoute::Started(_) => Routed::Started,
                    PromptRoute::Steered => Routed::Steered(Arc::clone(&injected)),
                };
                let reg = Arc::downgrade(self);
                let parent = parent.downgrade();
                let root = root.to_owned();
                drop(platform::spawn(async move {
                    let outcome =
                        NoticeOutcome::of_route(route, steered, &parent, request_id, prompt).await;
                    injected.fire();
                    let Some(reg) = reg.upgrade() else {
                        return;
                    };
                    for (id, rev, _, _, _) in group {
                        reg.settle_notice(&root, id, rev, outcome, &parent).await;
                    }
                }));
                Ok(routed)
            }
            Err(error) => {
                for (id, rev, _, _, _) in &group {
                    self.release_route(root, *id, *rev);
                }
                let active = !matches!(error, NanocodeError::AgentStopped) && !parent.is_stopped();
                let refused = refused_input(&error);
                for (id, rev, _, _, _) in group {
                    if refused {
                        self.next_completion_attempt(root, id, rev).await;
                    }
                    if active {
                        self.retry_completion(root, id, rev);
                    }
                }
                Err(Error::other(error))
            }
        }
    }
}
