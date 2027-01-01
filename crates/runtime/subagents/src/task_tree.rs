use super::model::AgentId;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Bound;

pub(super) fn unknown_agent(id: AgentId) -> std::io::Error {
    std::io::Error::other(format!(
        "unknown agent_id {id}: no agent in this task tree has that id. Call list_agents with include_completed=true for the ids that exist; do not retry this id."
    ))
}

#[derive(Default)]
pub(super) struct TaskTree {
    next_id: u64,
    nodes: BTreeMap<AgentId, Option<AgentId>>,
    sessions: HashMap<String, AgentId>,
    children: HashMap<Option<AgentId>, BTreeSet<AgentId>>,
}

impl TaskTree {
    pub(super) fn reserve(&mut self, parent: Option<AgentId>) -> std::io::Result<AgentId> {
        if let Some(parent) = parent
            && !self.nodes.contains_key(&parent)
        {
            return Err(std::io::Error::other(format!(
                "unknown parent_agent_id {parent}"
            )));
        }
        Ok(AgentId::next(&mut self.next_id))
    }

    pub(super) fn reserve_past(&mut self, id: AgentId) {
        self.next_id = self.next_id.max(id.get());
    }

    pub(super) const fn reserved_any(&self) -> bool {
        self.next_id > 0
    }

    pub(super) fn insert(
        &mut self,
        id: AgentId,
        session_id: String,
        parent: Option<AgentId>,
    ) -> std::io::Result<()> {
        let error = if id.get() == 0 {
            Some("agent ID must be greater than zero".to_owned())
        } else if id.get() == u64::MAX {
            Some("agent ID must be less than the maximum u64 value".to_owned())
        } else if self.nodes.contains_key(&id) {
            Some(format!("duplicate agent_id {id}"))
        } else if self.sessions.contains_key(&session_id) {
            Some(format!("duplicate subagent session ID {session_id}"))
        } else if let Some(parent) = parent
            && !self.nodes.contains_key(&parent)
        {
            Some(format!("unknown parent agent {parent}"))
        } else {
            None
        };
        if let Some(message) = error {
            return Err(std::io::Error::other(message));
        }
        self.nodes.insert(id, parent);
        self.sessions.insert(session_id, id);
        self.children.entry(parent).or_default().insert(id);
        self.next_id = self.next_id.max(id.get());
        Ok(())
    }

    pub(super) fn rebind(&mut self, id: AgentId, previous: &str, session_id: String) {
        if self.sessions.get(previous) == Some(&id) {
            self.sessions.remove(previous);
            self.sessions.insert(session_id, id);
        }
    }

    pub(super) fn contains(&self, id: AgentId) -> bool {
        self.nodes.contains_key(&id)
    }

    pub(super) fn agent_for_session(&self, session_id: &str) -> Option<AgentId> {
        self.sessions.get(session_id).copied()
    }

    pub(super) fn parent(&self, id: AgentId) -> Option<AgentId> {
        self.nodes.get(&id).copied().flatten()
    }

    pub(super) fn authorize(&self, session_id: &str, id: AgentId) -> std::io::Result<()> {
        if !self.contains(id) {
            return Err(unknown_agent(id));
        }
        if let Some(caller) = self.agent_for_session(session_id)
            && !self.is_descendant(id, caller)
        {
            return Err(std::io::Error::other(format!(
                "agent {caller} may only manage its descendants"
            )));
        }
        Ok(())
    }

    pub(super) fn ids(&self) -> Vec<AgentId> {
        self.nodes.keys().copied().collect()
    }

    pub(super) fn ids_after(&self, after: Option<AgentId>) -> impl Iterator<Item = AgentId> + '_ {
        self.nodes
            .range((
                after.map_or(Bound::Unbounded, Bound::Excluded),
                Bound::Unbounded,
            ))
            .map(|(id, _)| *id)
    }

    pub(super) fn children(&self, id: AgentId) -> impl Iterator<Item = AgentId> + '_ {
        self.children.get(&Some(id)).into_iter().flatten().copied()
    }

    pub(super) fn has_children(&self, id: AgentId) -> bool {
        self.children
            .get(&Some(id))
            .is_some_and(|children| !children.is_empty())
    }

    pub(super) fn subtree_postorder(&self, id: AgentId) -> std::io::Result<Vec<AgentId>> {
        if !self.contains(id) {
            return Err(unknown_agent(id));
        }
        let mut order = Vec::new();
        self.append_subtree_postorder(id, &mut order);
        Ok(order)
    }

    pub(super) fn all_postorder(&self) -> Vec<AgentId> {
        let mut order = Vec::with_capacity(self.nodes.len());
        for &root in self.children.get(&None).into_iter().flatten() {
            self.append_subtree_postorder(root, &mut order);
        }
        order
    }

    pub(super) fn is_descendant(&self, candidate: AgentId, ancestor: AgentId) -> bool {
        let mut parent = self.parent(candidate);
        while let Some(id) = parent {
            if id == ancestor {
                return true;
            }
            parent = self.parent(id);
        }
        false
    }

    fn append_subtree_postorder(&self, id: AgentId, order: &mut Vec<AgentId>) {
        for &child in self.children.get(&Some(id)).into_iter().flatten() {
            self.append_subtree_postorder(child, order);
        }
        order.push(id);
    }
}
