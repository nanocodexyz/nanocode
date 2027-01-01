use super::*;

fn encode_snapshot(
    root: &str,
    snapshot: Option<IoResult<durable::JournalSnapshot>>,
    cache: &durable::JournalCache,
) -> Option<IoResult<durable::EncodedJournal>> {
    snapshot.map(|s| {
        s.and_then(|s| {
            let _span = info_span!("subagent.journal.encode", session.root_id = root).entered();
            s.encode(cache)
        })
    })
}

impl Registry {
    async fn flush_finals(
        &self,
        root: &str,
        store: &dyn SubagentStore,
        finals: Vec<(JournalWrite, oneshot::Sender<IoResult<()>>)>,
        slot: &mut Option<nanocode_agent_core::backend::DeferredJournal>,
        saved: &mut Option<String>,
        recorded: &mut HashMap<String, Arc<str>>,
        cache: &mut durable::JournalCache,
        awaiting: Vec<oneshot::Sender<IoResult<()>>>,
    ) -> bool {
        if finals.is_empty() {
            return false;
        }
        if let Some(open) = slot.take() {
            let filled = self.fill_journal(root, open, saved, recorded, cache).await;
            acknowledge_deferred(
                self.this.get().cloned().unwrap_or_default(),
                root,
                awaiting,
                filled,
            );
        }
        for (write, done) in finals {
            *saved = None;
            let _ = done.send(self.save_write(root, store, write).await);
        }
        true
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn write_journal<'a>(
        &'a self,
        root: &'a str,
        requests: Vec<JournalRequest>,
        saved: &'a mut Option<String>,
        recorded: &'a mut HashMap<String, Arc<str>>,
        cache: &'a mut durable::JournalCache,
        fenced: bool,
        slot: &'a mut Option<nanocode_agent_core::backend::DeferredJournal>,
        deferrable: &'a mut bool,
        awaiting: &'a mut Vec<oneshot::Sender<IoResult<()>>>,
    ) -> RegistryFuture<'a, (bool, JournalSave)> {
        Box::pin(async move {
            let gate = self
                .claims
                .read(|c| c.restored.get(root).map(|g| g.borrow().clone()));
            let restoring = matches!(
                gate,
                Some(RestorationState::Loading | RestorationState::Failed(_))
            );
            let background = matches!(gate, None | Some(RestorationState::Ready)) && !fenced;
            let (mut waiters, mut finals) = (Vec::new(), Vec::new());
            for req in requests {
                match req {
                    JournalRequest::Stored(s) => cache.adopt(*s),
                    JournalRequest::Warmed(a) => cache.warm(a),
                    JournalRequest::Persist { scope: false, done } if restoring => {
                        let _ =
                            done.send(Err(Error::other("subagent task tree is still restoring")));
                    }
                    JournalRequest::Persist { scope, done } => waiters.push((scope, done)),
                    JournalRequest::Final { write, done } => finals.push((write, done)),
                }
            }
            let Some(store) = self.store_for(root) else {
                for done in waiters
                    .into_iter()
                    .map(|(_, d)| d)
                    .chain(finals.into_iter().map(|(_, d)| d))
                {
                    let _ = done.send(Err(Error::other("no subagent store is installed")));
                }
                return (true, JournalSave::Idle);
            };
            let Some(reg) = self.shared() else {
                return (true, JournalSave::Idle);
            };
            let mut owned_cache = std::mem::take(cache);
            let defer = *deferrable;
            let (snapshot, finished, waiters, returned_cache, wanted) = self
                .with_state(root, move |state, root| {
                    let _span =
                        info_span!("subagent.journal.collect", session.root_id = root).entered();
                    let frozen = || Err(Error::other("subagent journal is frozen for shutdown"));
                    let mut wanted = false;
                    let (snapshot, finished) = match state.scopes.get_mut(root) {
                        None => {
                            for (scope, done) in waiters.drain(..) {
                                let _ = done.send(if scope { Ok(()) } else { frozen() });
                            }
                            (None, true)
                        }
                        Some(scope) => {
                            if scope.life.frozen() {
                                let (scoped, unscoped): (Vec<_>, Vec<_>) =
                                    waiters.drain(..).partition(|(s, _)| *s);
                                waiters = scoped;
                                for (_, done) in unscoped {
                                    let _ = done.send(frozen());
                                }
                            }
                            if scope.life.released() {
                                for (_, done) in waiters.drain(..) {
                                    let _ = done.send(frozen());
                                }
                            }
                            wanted = !waiters.is_empty() || (background && !scope.life.frozen());
                            scope.cool(root, &reg, &mut owned_cache);
                            let snap = (wanted && !defer).then(|| {
                                owned_cache.track(
                                    reg.checkpoint_changes
                                        .update(|c| c.remove(root))
                                        .into_iter()
                                        .flatten(),
                                );
                                owned_cache.track(scope.sessions.take_changed());
                                let checkpoints = reg.checkpoints.get();
                                scope.journal_snapshot(root, &checkpoints, &mut owned_cache)
                            });
                            (snap, scope.life.frozen())
                        }
                    };
                    (snapshot, finished, waiters, owned_cache, wanted)
                })
                .await;
            *cache = returned_cache;
            if defer && wanted {
                let deferred = match slot {
                    Some(_) => Ok(true),
                    None => store.save_deferred(root).await.map(|open| {
                        let ok = open.is_some();
                        *slot = open;
                        ok
                    }),
                };
                match deferred {
                    Ok(true) => {
                        awaiting.extend(waiters.into_iter().map(|(_, d)| d));
                        let taken = if finals.is_empty() {
                            Vec::new()
                        } else {
                            std::mem::take(awaiting)
                        };
                        let closed = self
                            .flush_finals(
                                root,
                                store.as_ref(),
                                finals,
                                slot,
                                saved,
                                recorded,
                                cache,
                                taken,
                            )
                            .await;
                        return (finished || closed, JournalSave::Saved);
                    }
                    Ok(false) => {
                        *deferrable = false;
                        let requeued: Vec<_> = waiters
                            .into_iter()
                            .map(|(scope, done)| JournalRequest::Persist { scope, done })
                            .chain(
                                finals
                                    .into_iter()
                                    .map(|(write, done)| JournalRequest::Final { write, done }),
                            )
                            .collect();
                        return Box::pin(self.write_journal(
                            root, requeued, saved, recorded, cache, fenced, slot, deferrable,
                            awaiting,
                        ))
                        .await;
                    }
                    Err(error) => {
                        let save = if is_fenced(&error) {
                            JournalSave::Fenced
                        } else {
                            warn!(%error, root_session_id = %root, "could not save subagent journal");
                            JournalSave::Failed
                        };
                        for (_, done) in waiters {
                            let _ = done.send(Err(copy_error(&error)));
                        }
                        let closed = self
                            .flush_finals(
                                root,
                                store.as_ref(),
                                finals,
                                slot,
                                saved,
                                recorded,
                                cache,
                                Vec::new(),
                            )
                            .await;
                        return (finished || closed, save);
                    }
                }
            }
            let encoded = encode_snapshot(root, snapshot, cache);
            let attempted = encoded.is_some();
            let result = match encoded {
                None => Ok(()),
                Some(Err(e)) => Err(e),
                Some(Ok(encoded)) => {
                    let records = &encoded.records;
                    if waiters.is_empty() && saved.as_deref() == Some(encoded.payload.as_str()) {
                        self.acknowledge(root, &encoded.acknowledged);
                        cache.committed(encoded);
                        Ok(())
                    } else {
                        let payload = encoded.payload.clone();
                        let res = store
                            .save(root, payload.clone(), records.clone())
                            .instrument(info_span!(
                                "subagent.journal.save",
                                session.root_id = root,
                                payload.bytes = payload.len(),
                                record.count = records.len(),
                                record.bytes = records.iter().map(|(_, j)| j.len()).sum::<usize>(),
                                request.count = waiters.len()
                            ))
                            .await;
                        match res {
                            Ok(()) => {
                                self.acknowledge(root, &encoded.acknowledged);
                                cache.committed(encoded);
                                if store.records_sessions() {
                                    self.record_children(root, store.as_ref(), recorded).await;
                                }
                                *saved = Some(payload);
                                Ok(())
                            }
                            Err(e) => {
                                *saved = None;
                                Err(e)
                            }
                        }
                    }
                }
            };
            if waiters.is_empty()
                && let Err(error) = &result
                && !is_fenced(error)
            {
                warn!(%error, root_session_id = %root, "could not save subagent journal");
            }
            for (_, done) in waiters {
                let _ = done.send(result.as_ref().copied().map_err(copy_error));
            }
            let save = match &result {
                Ok(()) if attempted => JournalSave::Saved,
                Ok(()) => JournalSave::Idle,
                Err(e) if is_fenced(e) => JournalSave::Fenced,
                Err(_) => JournalSave::Failed,
            };
            let closed = self
                .flush_finals(
                    root,
                    store.as_ref(),
                    finals,
                    slot,
                    saved,
                    recorded,
                    cache,
                    Vec::new(),
                )
                .await;
            (finished || closed, save)
        })
    }

    #[inline(never)]
    pub(super) fn journal_snapshot<'a>(
        &'a self,
        root: &'a str,
        id: AgentId,
    ) -> RegistryFuture<'a, IoResult<SessionCheckpoint>> {
        Box::pin(async move {
            let (key, pending) = self
                .checkpoints
                .read(|c| {
                    c.get(&(root.to_owned(), id))
                        .map(|cp| (Arc::clone(&cp.key), cp.held().cloned()))
                })
                .ok_or_else(|| {
                    Error::other(format!("subagent {id} has no journaled checkpoint"))
                })?;
            match pending {
                Some(json) => durable::decode_checkpoint(&json, &key),
                None => {
                    let store = self
                        .store_for(root)
                        .ok_or_else(|| Error::other("no subagent store is installed"))?;
                    store
                        .load_record(root, &key)
                        .await
                        .and_then(|json| durable::decode_checkpoint(&json, &key))
                        .map_err(|e| {
                            Error::new(
                                e.kind(),
                                format!("subagent {id}'s checkpoint {key} is unreadable: {e}"),
                            )
                        })
                }
            }
        })
    }

    #[inline(never)]
    pub(super) fn fill_with<'a>(
        &'a self,
        root: &'a str,
        fill: nanocode_agent_core::backend::JournalFill,
        saved: &'a mut Option<String>,
        recorded: &'a mut HashMap<String, Arc<str>>,
        cache: &'a mut durable::JournalCache,
    ) -> RegistryFuture<'a, Option<Saving>> {
        Box::pin(async move {
            let (Some(store), Some(reg)) = (self.store_for(root), self.shared()) else {
                return None;
            };
            let mut owned_cache = std::mem::take(cache);
            let (snapshot, returned_cache) = self
                .with_state(root, move |state, root| {
                    let snapshot = state.scopes.get_mut(root).map(|scope| {
                        scope.cool(root, &reg, &mut owned_cache);
                        owned_cache.track(
                            reg.checkpoint_changes
                                .update(|c| c.remove(root))
                                .into_iter()
                                .flatten(),
                        );
                        owned_cache.track(scope.sessions.take_changed());
                        let checkpoints = reg.checkpoints.get();
                        scope.journal_snapshot(root, &checkpoints, &mut owned_cache)
                    });
                    (snapshot, owned_cache)
                })
                .await;
            *cache = returned_cache;
            let encoded = encode_snapshot(root, snapshot, cache);
            let Some(Ok(encoded)) = encoded else {
                if let Some(Err(error)) = encoded {
                    warn!(%error, root_session_id = %root, "could not encode subagent journal");
                }
                return None;
            };
            let payload = encoded.payload.clone();
            fill.send((payload.clone(), encoded.records.clone())).ok()?;
            let saving = encoded.acknowledged.clone();
            self.settle(root, &saving, |p| match p {
                durable::Payload::Unsaved(json) => durable::Payload::Saving(Arc::clone(json)),
                other => other.clone(),
            });
            cache.committed(encoded);
            if store.records_sessions() {
                self.record_children(root, store.as_ref(), recorded).await;
            }
            *saved = Some(payload);
            Some(saving)
        })
    }

    #[inline(never)]
    pub(super) fn record_children<'a>(
        &'a self,
        root: &'a str,
        store: &'a dyn SubagentStore,
        recorded: &'a mut HashMap<String, Arc<str>>,
    ) -> RegistryFuture<'a, ()> {
        Box::pin(async move {
            for (key, checkpoint) in self.child_checkpoints(root).await {
                let session_id = checkpoint.session_id().to_owned();
                if recorded.get(&session_id) == Some(&key) {
                    continue;
                }
                match store.record_session(root, checkpoint).await {
                    Ok(()) => {
                        self.release_recorded(root, &key);
                        recorded.insert(session_id, key);
                    }
                    Err(error) => {
                        warn!(%error, root_session_id = %root, %session_id, "could not record subagent session");
                    }
                }
            }
        })
    }

    #[inline(never)]
    pub(super) fn persist_durably<'a>(&'a self, root: &'a str) -> RegistryFuture<'a, IoResult<()>> {
        Box::pin(async move {
            self.request_journal(root, false)
                .instrument(info_span!(
                    "subagent.journal.persist",
                    session.root_id = root
                ))
                .await?;
            match self.store_for(root) {
                Some(store) => store.flush(root).await,
                None => Ok(()),
            }
        })
    }

    #[inline(never)]
    pub(super) fn save_scope<'a>(&'a self, root: &'a str) -> RegistryFuture<'a, IoResult<()>> {
        Box::pin(async move {
            self.request_journal(root, true)
                .instrument(info_span!(
                    "subagent.journal.snapshot",
                    session.root_id = root
                ))
                .await
        })
    }
}
