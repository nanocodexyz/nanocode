use nanocode::{
    AgentStatus, AgentUpdate, ModelSelection, Mutability, ScopedAgentUpdate, ServiceTier, Thinking,
    agent::events::AgentEventKind,
};
use nanocode_tui::{
    transcript::{CellKind, NoticeLevel},
    tree::{NodeStatus, TreeNode},
};

use crate::{
    app::{
        App, AppEvent, BtwUpdate, Ready, Redraw, TurnState, apply_tier, family_label, open_session,
        subagent_status,
    },
    focus::Scope,
    host::Route,
};

impl App {
    fn model_fixed(&mut self, model: &ModelSelection, route: Route) -> bool {
        if self.session_started && (*model != self.model || route != self.route) {
            self.flash(
                "the model is fixed for this thread; use /new before choosing another model",
            );
            return true;
        }
        false
    }

    pub(crate) fn request_switch(
        &mut self,
        model: ModelSelection,
        thinking: Thinking,
        tier: ServiceTier,
        route: Route,
    ) {
        let _span = self.action_span("request_switch");
        if self.model_fixed(&model, route) {
            return;
        }
        if !matches!(self.turn, TurnState::Idle) || self.starting {
            self.pending_switch = Some((model, thinking, tier, route));
            self.flash("settings will apply when the current turn finishes");
            return;
        }
        self.switch(model, thinking, tier, route);
    }

    pub(crate) fn switch(
        &mut self,
        model: ModelSelection,
        thinking: Thinking,
        tier: ServiceTier,
        route: Route,
    ) {
        let _span = self.action_span("switch");
        if self.model_fixed(&model, route) {
            return;
        }
        let capabilities = model.capabilities(nanocode::ModelTransport::Native);
        if let Err(error) = capabilities
            .check_thinking(thinking)
            .and_then(|()| capabilities.check_service_tier(tier))
        {
            self.notice(NoticeLevel::Error, error.to_string());
            return;
        }
        let Some(agent) = self.agent.clone() else {
            self.model = model;
            self.route = route;
            self.thinking = thinking;
            self.tier = tier;
            return;
        };
        let tx = self.tx.clone();
        let mutability = agent.capabilities();
        let started = self.session_started;
        let mutable = |s: Mutability| {
            matches!(s, Mutability::Anytime | Mutability::BetweenTurns)
                || s == Mutability::BeforeFirstPrompt && !started
        };
        let model_changed = model != self.model;
        let thinking_changed = thinking != self.thinking;
        let tier_changed = tier != self.tier;
        let in_place = route == self.route
            && model.family() == self.model.family()
            && (!model_changed || mutable(mutability.model))
            && (!thinking_changed || mutable(mutability.thinking))
            && (!tier_changed || mutable(mutability.service_tier));
        self.starting = true;
        if in_place {
            nanocode_platform::spawn_task(async move {
                let applied = async {
                    if model_changed {
                        agent.set_harness_model(model.clone()).await?;
                    }
                    if thinking_changed || model_changed {
                        agent.set_thinking(thinking).await?;
                    }
                    if tier_changed || model_changed {
                        apply_tier(&agent, &model, tier).await?;
                    }
                    Ok::<_, crate::host::Error>(())
                };
                let result = applied.await.map_or_else(
                    |error| Err(error.to_string()),
                    |()| {
                        let notice =
                            format!("using {model} · thinking {thinking} · {}", tier.as_str());
                        Ok((model, thinking, tier, notice))
                    },
                );
                drop(tx.send(AppEvent::Applied(result)));
            });
            return;
        }
        let host = self.host.clone();
        let previous = self.route.label(&self.model);
        let previous_family = self.model.family();
        nanocode_platform::spawn_task(async move {
            let ready = async {
                let session_id = agent.session_id().to_owned();
                let (next, events) = if started {
                    host.runtime
                        .switch(&agent, model.clone(), Some(thinking))
                        .await?
                } else {
                    host.start(&model, thinking, route).await?
                };
                if let Err(error) = apply_tier(&next, &model, tier).await {
                    drop(next.shutdown().await);
                    return Err(error);
                }
                drop(agent.flush().await);
                drop(agent.shutdown().await);
                let carried = if started {
                    format!("; conversation carried over, previous session {session_id} kept")
                } else {
                    String::new()
                };
                let notice = format!(
                    "switched {} {previous} → {} {} · thinking {thinking} · {} · new session {}{carried}",
                    family_label(&previous_family),
                    family_label(&model.family()),
                    route.label(&model),
                    tier.as_str(),
                    next.session_id()
                );
                Ok::<_, crate::host::Error>(Ready::fresh(
                    next, events, model, route, thinking, tier, notice, false,
                ))
            };
            let event = match ready.await {
                Ok(ready) => AppEvent::AgentReady(Box::new(ready)),
                Err(error) => AppEvent::AgentFailed(format!("switch failed: {error}")),
            };
            drop(tx.send(event));
        });
    }

    pub(crate) fn btw_update(&mut self, id: u64, update: BtwUpdate) {
        let Some(&(owner, cell)) = self.btw.get(&id) else {
            return;
        };
        let finished = matches!(update, BtwUpdate::Done | BtwUpdate::Failed(_));
        let failed = matches!(update, BtwUpdate::Failed(_));
        if !self.side_owns(id, owner) {
            self.btw.remove(&id);
            return;
        }
        let Some(transcript) = self.side_transcript_mut() else {
            return;
        };
        if let (BtwUpdate::Message(text), Some(CellKind::Btw { answer, .. })) =
            (&update, transcript.get(cell))
            && text.starts_with(answer.as_str())
        {
            let start = answer.len();
            if start < text.len() {
                transcript.append(cell, &text[start..]);
            }
        } else {
            transcript.update(cell, |kind| {
                if let CellKind::Btw { answer, done, .. } = kind {
                    match update {
                        BtwUpdate::Message(text) => *answer = text,
                        BtwUpdate::Done => *done = true,
                        BtwUpdate::Failed(error) => {
                            *done = true;
                            answer.push_str(&format!("\n\n*side question failed: {error}*"));
                        }
                    }
                }
            });
        }
        if finished {
            self.btw.remove(&id);
            self.side_answered(id, cell, failed);
        }
    }

    pub(crate) fn subagent(&mut self, scoped: ScopedAgentUpdate) -> Redraw {
        let scope = match self.scope_of(&scoped.root_session_id) {
            Some(scope) => scope,
            None if self.agent.is_none() => Scope::Main,
            None => return Redraw::None,
        };
        match scoped.update {
            AgentUpdate::Added(descriptor) => {
                self.track_subagent(scope, &descriptor);
                let id = scope.tree_id(descriptor.id);
                let mut existing = None;
                self.tree.update(&id, |node| {
                    existing = Some((node.status, node.label.clone()))
                });
                let (status, label) = existing.unwrap_or_else(|| {
                    (
                        NodeStatus::Pending,
                        format!("{}#{} {}", scope.prefix(), descriptor.id, descriptor.role),
                    )
                });
                self.tree.upsert(TreeNode {
                    id,
                    parent: descriptor.parent.map(|parent| scope.tree_id(parent)),
                    label,
                    detail: descriptor
                        .task
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_owned(),
                    status,
                });
                Redraw::Streaming
            }
            AgentUpdate::Status { id, status } | AgentUpdate::Completion { id, status, .. } => {
                if matches!(status, AgentStatus::Interrupted) && scope == Scope::Main {
                    self.refresh_agents();
                }
                let (node_status, detail) = subagent_status(&status);
                self.tree.update(&scope.tree_id(id), |node| {
                    if node.status != NodeStatus::Closed {
                        node.status = node_status;
                    }
                    if !detail.is_empty() {
                        node.detail = detail;
                    }
                });
                Redraw::Streaming
            }
            AgentUpdate::Event { id, event, .. } => {
                let payload = matches!(
                    event.kind,
                    AgentEventKind::RunStarted
                        | AgentEventKind::ToolCall
                        | AgentEventKind::AssistantMessage
                )
                .then(|| serde_json::from_str::<serde_json::Value>(event.payload.get()).ok())
                .flatten();
                let changed = self.subagent_event(scope, id, &event, payload.as_ref());
                let mut redraw = if changed && self.focus_of(scope) == Some(id) {
                    Redraw::Streaming
                } else {
                    Redraw::None
                };
                let key = scope.tree_id(id);
                if event.kind == AgentEventKind::RunStarted
                    && let Some(model) = payload.as_ref().and_then(|p| p["model"].as_str())
                {
                    let model = model.to_owned();
                    self.tree.update(&key, |node| {
                        let role = node
                            .label
                            .split(" · ")
                            .next()
                            .unwrap_or_default()
                            .to_owned();
                        node.label = format!("{role} · {model}");
                    });
                    redraw = Redraw::Streaming;
                }
                let detail = payload.and_then(|p| match event.kind {
                    AgentEventKind::ToolCall => p["tool"].as_str().map(|tool| {
                        format!("▸ {}", crate::events::tool_label(tool, &p["arguments"]))
                    }),
                    AgentEventKind::AssistantMessage => p["text"]
                        .as_str()
                        .and_then(|text| text.lines().find(|line| !line.trim().is_empty()))
                        .map(str::to_owned),
                    _ => None,
                });
                if let Some(detail) = detail {
                    self.tree.update(&key, |node| {
                        node.detail = detail;
                        if node.status == NodeStatus::Idle {
                            node.status = NodeStatus::Running;
                        }
                    });
                    redraw = Redraw::Streaming;
                }
                redraw
            }
            AgentUpdate::Message(_) => Redraw::None,
        }
    }

    pub(crate) fn open_session_picker(&mut self) {
        let _span = self.action_span("open_session_picker");
        let Some(store) = self.host.config.store.clone() else {
            self.flash("sessions are not saved with --ephemeral");
            return;
        };
        let workspace = self.host.config.workspace.clone();
        let tx = self.tx.clone();
        nanocode_platform::spawn_task(async move {
            let sessions = store
                .list_page(Some(workspace.as_path()), usize::MAX, |record| {
                    crate::sessions::user_facing(record.lineage.origin)
                })
                .await
                .map_err(|error| error.to_string());
            drop(tx.send(AppEvent::Sessions(sessions)));
        });
    }

    pub(crate) fn resume(&mut self, session_id: String) {
        let _span = self.action_span("resume");
        if !matches!(self.turn, TurnState::Idle) {
            self.flash("interrupt the running turn (esc) before resuming another session");
            return;
        }
        if self.session_id().as_deref() == Some(session_id.as_str()) {
            self.flash("already in this session");
            return;
        }
        if let Some(block) = crate::rex::current_block() {
            if self.starting {
                self.flash("wait for the session to finish starting");
                return;
            }
            let tx = self.tx.clone();
            let generation = self.generation;
            self.starting = true;
            nanocode_platform::spawn_task(async move {
                let result = crate::rex::focus_live_session(&block, &session_id).await;
                drop(tx.send(AppEvent::RexResume {
                    generation,
                    session_id,
                    result,
                }));
            });
        } else {
            self.resume_here(session_id);
        }
    }

    fn replace_session<Fut>(
        &mut self,
        build: impl FnOnce(crate::host::Host) -> Fut + Send + 'static,
    ) where
        Fut: Future<Output = std::result::Result<Ready, String>> + Send,
    {
        let previous = self.agent.take();
        let host = self.host.clone();
        let tx = self.tx.clone();
        self.starting = true;
        self.generation += 1;
        nanocode_platform::spawn_task(async move {
            if let Some(previous) = previous {
                drop(previous.flush().await);
                drop(previous.shutdown().await);
            }
            let event = match build(host).await {
                Ok(ready) => AppEvent::AgentReady(Box::new(ready)),
                Err(error) => AppEvent::AgentFailed(error),
            };
            drop(tx.send(event));
        });
    }

    pub(crate) fn resume_here(&mut self, session_id: String) {
        self.replace_session(move |host| async move {
            open_session(&host, &session_id, None, None)
                .await
                .map_err(|error| format!("resume failed: {error}"))
        });
    }

    pub(crate) fn new_session(&mut self) {
        let _span = self.action_span("new_session");
        if !matches!(self.turn, TurnState::Idle) {
            self.flash("interrupt the running turn (esc) before starting a new session");
            return;
        }
        let (model, route, thinking, tier) =
            (self.model.clone(), self.route, self.thinking, self.tier);
        self.replace_session(move |host| async move {
            let ready = async {
                let (agent, events) = host.start(&model, thinking, route).await?;
                apply_tier(&agent, &model, tier).await?;
                let notice = format!("new session {}", agent.session_id());
                Ok::<_, crate::host::Error>(Ready::fresh(
                    agent, events, model, route, thinking, tier, notice, true,
                ))
            };
            ready.await.map_err(|error| error.to_string())
        });
    }

    pub(crate) fn compact(&mut self) {
        let _span = self.action_span("compact");
        let Some(agent) = self.agent.clone() else {
            return;
        };
        if !matches!(self.turn, TurnState::Idle) {
            self.flash("wait for the turn to finish before compacting");
            return;
        }
        if let Some(gateway) = &self.host.config.gateway
            && self.route == Route::Native
            && !gateway.compacts(&self.model)
        {
            self.notice(
                NoticeLevel::Warning,
                format!(
                    "the {} gateway does not support compaction; use /new to start a fresh thread",
                    gateway.name()
                ),
            );
            return;
        }
        let tx = self.tx.clone();
        let since = self.transcript.len();
        self.flash("compacting…");
        nanocode_platform::spawn_task(async move {
            let event = match agent.compact().await {
                Ok(()) => AppEvent::Compacted { since },
                Err(error) => {
                    AppEvent::Notice(NoticeLevel::Error, format!("compaction failed: {error}"))
                }
            };
            drop(tx.send(event));
        });
    }
}
