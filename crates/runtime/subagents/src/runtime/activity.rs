use super::{
    Completion, Registry, RestorationState, SubagentControl, completion_continuation_prompt,
};
use crate::model::{AgentId, AgentStatus};
use nanocode_agent_core::Agent;
use serde::Serialize;
use std::{
    io::{Error, Result},
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Restoration {
    #[default]
    Restored,
    Restoring,
    Failed(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SubagentActivity {
    pub revision: u64,
    pub durable: bool,
    pub restoration: Restoration,
    pub active: Vec<AgentId>,
    pub resuming: Vec<AgentId>,
    pub pending_completions: Vec<(AgentId, u64)>,
    pub pending_messages: Vec<AgentId>,
    pub checkpoint_captures: usize,
}

impl SubagentActivity {
    #[must_use]
    pub const fn is_quiescent(&self) -> bool {
        !matches!(self.restoration, Restoration::Restoring)
            && self.active.is_empty()
            && self.resuming.is_empty()
            && self.pending_completions.is_empty()
            && self.pending_messages.is_empty()
            && self.checkpoint_captures == 0
    }
}

#[derive(Clone)]
pub struct RunningSubagents {
    control: SubagentControl,
    root: String,
    ids: Vec<AgentId>,
}

#[derive(Clone, Debug)]
pub struct SubagentCompletion {
    pub agent_id: AgentId,
    pub status: AgentStatus,
    pub prompt: String,
}

fn not_root(root: &str) -> String {
    format!("{root} is a subagent session, not a root session")
}

impl Registry {
    pub async fn activity(&self, root: &str) -> SubagentActivity {
        let revision = *self.revision.borrow();
        let durable = self.store_for(root).is_some();
        let (gate, reserved) = self.claims.read(|c| {
            (
                c.restored.get(root).map(|g| g.borrow().clone()),
                c.reserved.contains_key(root),
            )
        });
        let restoration = match gate {
            None if reserved => Restoration::Restoring,
            None | Some(RestorationState::Ready) => Restoration::Restored,
            Some(RestorationState::Failed(error)) => {
                return SubagentActivity {
                    revision,
                    durable,
                    restoration: Restoration::Failed(error),
                    ..Default::default()
                };
            }
            Some(RestorationState::Loading | RestorationState::Resuming) => Restoration::Restoring,
        };
        let resuming = self
            .pending_resume
            .read(|p| p.get(root).map(|ids| ids.iter().copied().collect()))
            .unwrap_or_default();
        let checkpoint_captures = self
            .kept_scope_locks(root)
            .map_or(0, |l| l.pending_checkpoints.load(Ordering::Acquire));
        let mut activity = SubagentActivity {
            revision,
            durable,
            restoration,
            resuming,
            checkpoint_captures,
            ..Default::default()
        };
        self.with_state(root, move |state, root| {
            if state.root_by_session.contains_key(root) {
                activity.restoration = Restoration::Failed(not_root(root));
                return activity;
            }
            let Some(scope) = state.scopes.get(root) else {
                return activity;
            };
            for (id, session) in scope.sessions.iter() {
                if session.active() || session.status.is_active() {
                    activity.active.push(id);
                }
                if session.descriptor.parent.is_none()
                    && session.status.wakes_parent()
                    && let Completion::Pending { revision, .. } = session.completion
                {
                    activity.pending_completions.push((id, revision));
                }
            }
            for pending in scope.cold_pending.values() {
                activity.active.extend(pending.unstarted.iter().copied());
                activity
                    .pending_completions
                    .extend(pending.completions.iter().copied());
            }
            activity.pending_messages = scope
                .messages
                .pending_recipients()
                .filter(|id| {
                    scope.sessions.get(id).is_some_and(|s| {
                        (s.harness().is_some() || s.stored_runtime.recoverable())
                            && !matches!(s.status, AgentStatus::Closing | AgentStatus::Closed)
                    })
                })
                .collect();
            activity.active.sort_unstable();
            activity.pending_completions.sort_unstable();
            activity.pending_messages.sort_unstable();
            activity
        })
        .await
    }

    pub async fn deliver_completions(
        self: &Arc<Self>,
        parent: &Agent,
        root: &str,
    ) -> Vec<(AgentId, Result<bool>)> {
        if self.await_restored(root).await.is_err() {
            return Vec::new();
        }
        let pending = self.activity(root).await.pending_completions;
        let mut results = Vec::with_capacity(pending.len());
        for (id, revision) in pending {
            results.push((id, self.continue_parent(parent, root, id, revision).await));
        }
        results
    }

    pub async fn await_restored_root(self: &Arc<Self>, parent: &Agent, root: &str) {
        if self.await_restored(root).await.is_ok() {
            if self.needs_root_watch(root).await {
                self.watch_root(root, parent);
            }
            if !self.activity(root).await.pending_completions.is_empty() {
                let _ = self.deliver_completions(parent, root).await;
            }
            self.resume_completion_turns(root, parent).await;
        }
    }

    pub async fn persist(&self, root: &str) -> Result<()> {
        if self.store_for(root).is_none() {
            return Ok(());
        }
        let skip = self
            .with_state(root, |state, root| {
                if state.root_by_session.contains_key(root) {
                    return Err(Error::other(not_root(root)));
                }
                Ok(state.scopes.get(root).is_none_or(|s| s.life.frozen()))
            })
            .await?;
        if skip
            || self.claims.read(|c| {
                c.restored
                    .get(root)
                    .is_some_and(|g| matches!(*g.borrow(), RestorationState::Failed(_)))
            })
        {
            return Ok(());
        }
        self.persist_durably(root).await
    }
}

impl SubagentControl {
    pub async fn activity(&self, root: &str) -> SubagentActivity {
        self.registry.activity(root).await
    }

    pub async fn activity_after(&self, root: &str, revision: u64) -> SubagentActivity {
        let mut changes = self.registry.revision.subscribe();
        drop(changes.wait_for(|current| *current != revision).await);
        self.registry.activity(root).await
    }

    pub async fn deliver_completions(
        &self,
        parent: &Agent,
        root: &str,
    ) -> Vec<(AgentId, Result<bool>)> {
        self.registry.deliver_completions(parent, root).await
    }

    pub async fn await_restored(&self, parent: &Agent, root: &str) {
        self.registry.await_restored_root(parent, root).await;
    }

    pub async fn persist(&self, root: &str) -> Result<()> {
        self.registry.persist(root).await
    }

    pub async fn running(&self, root: &str) -> Option<RunningSubagents> {
        let ids: Vec<_> = self
            .active(root)
            .await
            .ok()?
            .into_iter()
            .filter(|e| e.status.is_active())
            .map(|e| e.agent_id)
            .collect();
        (!ids.is_empty()).then(|| RunningSubagents {
            control: self.clone(),
            root: root.to_owned(),
            ids,
        })
    }

    pub async fn stop_all(&self, root: &str, timeout: Duration) -> Option<bool> {
        let active = self
            .active(root)
            .await
            .is_ok_and(|agents| agents.iter().any(|e| e.status.is_active()));
        active.then_some(
            nanocode_platform::timeout(timeout, self.cancel_all(root))
                .await
                .is_ok(),
        )
    }
}

impl RunningSubagents {
    pub fn ids(&self) -> &[AgentId] {
        &self.ids
    }

    pub async fn next_completion(&self, timeout: Duration) -> Option<SubagentCompletion> {
        let mut changes = self.control.registry.revision.subscribe();
        let next = async {
            loop {
                let agents = self
                    .control
                    .registry
                    .directory_of(&self.root, &self.ids)
                    .await
                    .ok()?;
                let mut active = false;
                for entry in agents {
                    match entry.status {
                        s if s.is_active() => active = true,
                        AgentStatus::Closed => {}
                        status => {
                            return Some(SubagentCompletion {
                                agent_id: entry.agent_id,
                                prompt: completion_continuation_prompt(entry.agent_id, &status),
                                status,
                            });
                        }
                    }
                }
                if !active {
                    return None;
                }
                changes.changed().await.ok()?;
            }
        };
        nanocode_platform::timeout(timeout, next)
            .await
            .ok()
            .flatten()
    }
}
