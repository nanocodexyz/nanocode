use std::sync::{Arc, Weak};

use nanocode_agent_core::backend::{AgentFactory, ChildJournal};
use nanocode_subagents::{Registry, SubagentActivity, SubagentControl};

use crate::{
    Agent, ChildHost, RemoteChildren, SubagentUpdates,
    configuration::DelegationTools,
    runtime::{Delegation, Ownership},
};

pub(crate) struct Wiring {
    pub(crate) continuation: bool,
    pub(crate) limit: usize,
    pub(crate) owners: Weak<Ownership>,
    pub(crate) services: Weak<dyn crate::configuration::HostServices>,
    pub(crate) coordination: Option<Arc<dyn nanocode_subagents::Coordination>>,
    pub(crate) gates: Option<Arc<nanocode_gates::GateFacts>>,
}

pub(crate) struct Delegates {
    control: SubagentControl,
    registry: Arc<Registry>,
}

impl Delegates {
    pub(crate) fn open(wiring: Wiring) -> (Arc<Self>, SubagentUpdates) {
        let (registry, control, updates) = nanocode_subagents::channel(wiring.limit);
        registry.set_coordination(wiring.coordination);
        if let Some(facts) = &wiring.gates {
            registry.keep_gate_facts(crate::gate_children(facts));
        }
        if wiring.continuation {
            let owners = wiring.owners;
            registry.set_parent_resolver(Arc::new(move |session_id: &str| {
                owners.upgrade()?.agent(session_id)
            }));
        }
        let released = wiring.services;
        registry.set_session_released(Arc::new(move |session_id: &str| {
            if let Some(services) = released.upgrade() {
                services.unregister(session_id);
            }
        }));
        (Arc::new(Self { control, registry }), updates)
    }

    pub(crate) async fn activity(&self, root: &str) -> SubagentActivity {
        self.control.activity(root).await
    }

    pub(crate) async fn activity_after(&self, root: &str, revision: u64) -> SubagentActivity {
        self.control.activity_after(root, revision).await
    }

    pub(crate) async fn await_restored(&self, parent: &Agent, root: &str) {
        self.control.await_restored(parent, root).await;
    }

    pub(crate) const fn control(&self) -> &SubagentControl {
        &self.control
    }

    pub(crate) async fn deliver_completions(&self, parent: &Agent, root: &str) -> bool {
        self.control
            .deliver_completions(parent, root)
            .await
            .into_iter()
            .any(|(_, routed)| matches!(routed, Ok(true)))
    }

    pub(crate) async fn persist(&self, root: &str) -> std::io::Result<()> {
        self.control.persist(root).await
    }

    pub(crate) fn release_journal(&self, root: &str, journal: &ChildJournal) {
        self.registry.release_journal(root, journal);
    }

    pub(crate) fn remote(
        &self,
        host: Arc<dyn ChildHost>,
    ) -> (Arc<RemoteChildren>, Arc<dyn AgentFactory>) {
        let remote = RemoteChildren::new(host, &self.registry);
        let factory = remote.factory();
        (remote, factory)
    }

    pub(crate) fn reserve_journal(&self, root: &str, journal: ChildJournal) -> bool {
        self.registry.reserve_journal(root, journal)
    }

    pub(crate) async fn shutdown(&self) {
        self.control.shutdown().await;
    }

    pub(crate) fn tools(&self) -> Arc<dyn DelegationTools> {
        Arc::new(Delegation(Arc::clone(&self.registry)))
    }
}
