use std::{
    collections::BTreeMap,
    sync::{Arc, Weak},
};

use nanocode_agent_core::AgentHandle;
use nanocode_board::sim::{Mutation, mutated};
use nanocode_dispatch::{Agent, AgentPhase};
use nanocode_dispatcher::{Pool, PoolError, PoolFuture, Start};
use nanocode_sync::Atom;
use serde_json::Value;

use crate::{AgentId, AgentStatus, AgentTask, Registry, start_agent};

pub type PoolClock = Arc<dyn Fn() -> u64 + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ended {
    Completed(String),
    Failed(String),
    Stopped,
}

#[derive(Clone)]
struct Placed {
    id: AgentId,
    agent: Agent,
    idle_since_ms: Option<u64>,
    ended: Option<Ended>,
}

impl Placed {
    fn listed(&self) -> Agent {
        let mut a = self.agent.clone();
        if mutated(Mutation::PoolForgetsIntent) {
            a.intent = None;
        }
        a
    }
}

pub struct SubagentPool {
    parent: AgentHandle,
    registry: Weak<Registry>,
    session: String,
    now_ms: PoolClock,
    placed: Atom<BTreeMap<String, Placed>>,
}

impl SubagentPool {
    pub fn new(
        parent: AgentHandle,
        registry: Arc<Registry>,
        session: impl Into<String>,
        now_ms: impl Fn() -> u64 + Send + Sync + 'static,
    ) -> Self {
        Self::clocked(parent, &registry, session, Arc::new(now_ms))
    }
    pub fn clocked(
        parent: AgentHandle,
        registry: &Arc<Registry>,
        session: impl Into<String>,
        now_ms: PoolClock,
    ) -> Self {
        Self {
            parent,
            registry: Arc::downgrade(registry),
            session: session.into(),
            now_ms,
            placed: Atom::new(BTreeMap::new()),
        }
    }
    pub fn ended(&self, agent: &str) -> Option<Ended> {
        self.placed
            .read(|m| m.get(agent).and_then(|p| p.ended.clone()))
    }
    pub fn session(&self) -> &str {
        &self.session
    }
    pub fn agent_id(&self, agent: &str) -> Option<AgentId> {
        self.placed.read(|m| m.get(agent).map(|p| p.id))
    }
    fn registry(&self) -> Result<Arc<Registry>, PoolError> {
        self.registry
            .upgrade()
            .ok_or_else(|| PoolError::Unknown("the subagent registry stopped".into()))
    }
}

impl Pool for SubagentPool {
    fn agents(&self) -> PoolFuture<'_, Vec<Agent>> {
        Box::pin(async move {
            let listed = match self.registry() {
                Ok(reg) => reg.directory(&self.session, true, false).await.ok(),
                Err(_) => None,
            };
            let Some(listed) = listed else {
                return self
                    .placed
                    .read(|m| m.values().map(Placed::listed).collect());
            };
            let now = (self.now_ms)();
            self.placed.update(|m| {
                m.retain(|_, p| {
                    let Some(e) = listed.iter().find(|e| e.agent_id == p.id) else {
                        return false;
                    };
                    let mut idle = |ended| {
                        p.ended = Some(ended);
                        AgentPhase::Idle {
                            since_ms: *p.idle_since_ms.get_or_insert(now),
                        }
                    };
                    use AgentStatus as S;
                    p.agent.phase = match &e.status {
                        S::Pending => AgentPhase::Starting,
                        S::Running => {
                            (p.idle_since_ms, p.ended) = (None, None);
                            AgentPhase::Busy
                        }
                        S::Closing => AgentPhase::Retiring,
                        S::Closed => return false,
                        S::Completed { output } => idle(Ended::Completed(output.to_string())),
                        S::Failed { error } => idle(Ended::Failed(error.clone())),
                        S::Interrupted => idle(Ended::Stopped),
                    };
                    true
                });
                m.values().map(Placed::listed).collect()
            })
        })
    }

    fn start(&self, start: Start) -> PoolFuture<'_, Result<(), PoolError>> {
        Box::pin(async move {
            if self.placed.read(|m| m.contains_key(&start.agent)) {
                return Ok(());
            }
            let reg = self.registry()?;
            let task = AgentTask {
                role: start.spawn.domain.role.clone(),
                task: start.brief.text.clone(),
                output_schema: Value::Object(serde_json::Map::new()),
            };
            let rep = start_agent(&self.parent, &reg, &self.session, task)
                .await
                .map_err(|e| PoolError::Placement(e.to_string()))?;
            let agent = Agent {
                id: start.agent.clone(),
                domain: start.spawn.domain,
                cost_nano_usd: start.spawn.cost_nano_usd,
                intent: Some(start.spawn.intent),
                phase: AgentPhase::Starting,
            };
            let placed = Placed {
                id: rep.agent_id,
                agent,
                idle_since_ms: None,
                ended: None,
            };
            self.placed.update(|m| {
                m.insert(start.agent.clone(), placed.clone());
            });
            Ok(())
        })
    }

    fn retire<'a>(&'a self, agent: &'a str) -> PoolFuture<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let Some(id) = self.agent_id(agent) else {
                return Ok(());
            };
            if !mutated(Mutation::PoolRetireKeepsAgent) {
                self.registry()?
                    .close(&self.session, id)
                    .await
                    .map_err(|e| PoolError::Unknown(e.to_string()))?;
            }
            self.placed.update(|m| {
                m.remove(agent);
            });
            Ok(())
        })
    }
}
