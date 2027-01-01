pub use nanocode_tool_runtime::attachment::{
    AttachmentError, Runner, RunnerEvent, RunnerPool, RunnerProtocol, RunnerServerConfig,
    RunnerStatus,
};

use nanocode_sync::{Atom, Map, OnceCell, Signal, Slot, mpsc, oneshot, watch};
use std::sync::Arc;

type Startup = watch::Receiver<Option<Result<(), AttachmentError>>>;

pub(crate) struct RunnerAgents {
    pool: RunnerPool,
    pending: Slot<Pending>,
    startup: Atom<Vec<Startup>>,
    activated: Signal,
    code_mode_hosts: Atom<Map<String, bool>>,
    agents: Atom<Map<String, Listener>>,
    folded: Atom<Map<String, (crate::WeakAgent, String)>>,
    initialized: OnceCell<Result<(), AttachmentError>>,
}

const NOTICE_PREFIX: &str = "Runner ";
const NO_RUNNERS: &str = "Runner mounts and hands: none connected.";

struct Pending {
    events: mpsc::UnboundedReceiver<RunnerEvent>,
    runners: Vec<Runner>,
    servers: Vec<RunnerServerConfig>,
}

struct Notice {
    text: String,
    prefix: Option<String>,
    completed: Option<oneshot::Sender<nanocode_agent_core::Result<()>>>,
}

#[derive(Clone)]
struct Listener {
    agent: crate::WeakAgent,
    notices: Option<mpsc::UnboundedSender<Notice>>,
}

impl Listener {
    fn listens(&self) -> bool {
        self.agent.is_live() && self.notices.as_ref().is_none_or(|n| !n.is_closed())
    }
}

fn remove_key<V: Clone>(atom: &Atom<Map<String, V>>, key: &str) {
    if atom.read(|m| m.contains_key(key)) {
        atom.update(|m| {
            m.remove(key);
        });
    }
}

fn host_configured(hosts: &Map<String, bool>, session_id: &str, parent: Option<&str>) -> bool {
    hosts
        .get(session_id)
        .copied()
        .or_else(|| parent.and_then(|p| hosts.get(p).copied()))
        .unwrap_or(false)
}

impl RunnerAgents {
    pub(crate) fn new(
        pool: RunnerPool,
        runners: Vec<Runner>,
        servers: Vec<RunnerServerConfig>,
    ) -> Arc<Self> {
        let events = pool.subscribe();
        Arc::new(Self {
            pool,
            initialized: OnceCell::new(),
            pending: Slot::new(Some(Pending {
                events,
                runners,
                servers,
            })),
            startup: Atom::default(),
            activated: Signal::new(),
            code_mode_hosts: Atom::default(),
            agents: Atom::default(),
            folded: Atom::default(),
        })
    }

    pub(crate) fn activate(self: &Arc<Self>) {
        let Ok(runtime) = nanocode_platform::Handle::try_current() else {
            return;
        };
        let Some(Pending {
            mut events,
            runners,
            servers,
        }) = self.pending.take()
        else {
            return;
        };
        let weak = Arc::downgrade(self);
        runtime.spawn(async move {
            while let Some(event) = events.recv().await {
                let Some(agents) = weak.upgrade() else { break };
                agents.notify(event);
            }
        });
        let mut startup: Vec<_> = runners
            .into_iter()
            .map(|r| match self.pool.keep_connected(r) {
                Ok(started) => started,
                Err(error) => watch::channel(Some(Err(error))).1,
            })
            .collect();
        for server in servers {
            let pool = self.pool.clone();
            let (receipt, result) = watch::channel(None);
            runtime.spawn(async move {
                let outcome = match pool.listen(server).await {
                    Ok(_) => Ok(()),
                    Err(error) => {
                        pool.report_failure("runner-server", error.to_string());
                        Err(error)
                    }
                };
                receipt.send_replace(Some(outcome));
            });
            startup.push(result);
        }
        self.startup.set(startup);
        self.activated.fire();
    }

    pub(crate) async fn initialize(self: &Arc<Self>) -> Result<(), AttachmentError> {
        nanocode_platform::Handle::try_current()
            .map_err(|e| AttachmentError::Transport(e.to_string().into()))?;
        self.activate();
        self.activated.wait().await;
        self.initialized
            .get_or_init(|| async {
                let mut result = Ok(());
                for mut receipt in self.startup.get().iter().cloned() {
                    let outcome = loop {
                        if let Some(outcome) = receipt.borrow().clone() {
                            break outcome;
                        }
                        if receipt.changed().await.is_err() {
                            break Err(AttachmentError::Transport(
                                "runner startup stopped before completion".into(),
                            ));
                        }
                    };
                    if result.is_ok() {
                        result = outcome;
                    }
                }
                result
            })
            .await
            .clone()
    }

    fn summary(&self) -> Option<String> {
        let runners = self.pool.list();
        let ready = |p| {
            runners
                .iter()
                .filter(move |r| r.status == RunnerStatus::Ready && r.protocol == p)
        };
        let mounts: Vec<_> = ready(RunnerProtocol::Tools)
            .map(|r| format!("/{} (mode: {:?}, tools: {})", r.name, r.mode, r.tool_count))
            .collect();
        let executors: Vec<_> = ready(RunnerProtocol::CodeMode)
            .map(|r| {
                let dir = r
                    .workspace
                    .as_ref()
                    .map_or_else(|| "unadvertised".into(), |p| p.display().to_string());
                format!(
                    "{} (mode: {:?}, directory: {dir}, tools: {})",
                    r.name, r.mode, r.tool_count
                )
            })
            .collect();
        if mounts.is_empty() && executors.is_empty() {
            return None;
        }
        let mut summary = if mounts.is_empty() {
            "Runner mounts: none.".to_owned()
        } else {
            format!(
                "Runner mounts currently available: {}. Workspace tools accept an optional workdir: omit it for the default host or select an attached runner with /<runner-name>/...; paths below that root map to its workspace. Process input uses the returned logical session_id, and patches use absolute paths within one host.",
                mounts.join("; ")
            )
        };
        if !executors.is_empty() {
            summary.push_str(&format!(
                " Hands connected: {}. Each Code Mode cell runs on one machine. \
                 In a cell, call `tools.hands()` to list attached hands. \
                 Pass `hand: \"<name>\"` in a tool call's arguments to run it on that hand.",
                executors.join("; ")
            ));
        }
        Some(summary)
    }

    fn notify(&self, event: RunnerEvent) {
        let notice = match event {
            RunnerEvent::StatusChanged { info } => match info.status {
                RunnerStatus::Ready | RunnerStatus::Disconnected | RunnerStatus::Failed(_) => {
                    let target = match info.protocol {
                        RunnerProtocol::Tools => format!("/{}", info.name),
                        RunnerProtocol::CodeMode => format!("hand {}", info.name),
                    };
                    format!(
                        "Runner {target} status: {:?}. {}",
                        info.status,
                        self.status_summary()
                    )
                }
                RunnerStatus::Connecting => return,
            },
            RunnerEvent::Failed { name, error } => {
                format!("Runner /{name} failed: {error}. {}", self.status_summary())
            }
        };
        let mut stale = false;
        for (session_id, listener) in self.agents.get().iter() {
            stale |= !listener.agent.is_live()
                || self.notices(session_id).is_none_or(|notices| {
                    notices
                        .send(Notice {
                            text: notice.clone(),
                            prefix: Some(NOTICE_PREFIX.to_owned()),
                            completed: None,
                        })
                        .is_err()
                });
        }
        if stale {
            self.agents
                .update(|agents| agents.retain(|_, l| l.listens()));
        }
    }

    fn notices(&self, session_id: &str) -> Option<mpsc::UnboundedSender<Notice>> {
        if let Some(notices) = self.agents.read(|a| a.get(session_id)?.notices.clone()) {
            return Some(notices);
        }
        let (notices, mut receiver) = mpsc::unbounded_channel::<Notice>();
        let (installed, worker) = self.agents.try_update(|agents| {
            let l = agents.get_mut(session_id)?;
            Some((
                l.notices.get_or_insert_with(|| notices.clone()).clone(),
                l.agent.clone(),
            ))
        })?;
        if !installed.same_channel(&notices) {
            return Some(installed);
        }
        nanocode_platform::spawn_task(async move {
            while let Some(mut notice) = receiver.recv().await {
                while notice.completed.is_none()
                    && let Ok(next) = receiver.try_recv()
                {
                    notice = next;
                }
                let outcome = worker
                    .append_developer_notice(notice.text, notice.prefix)
                    .await
                    .unwrap_or(Err(crate::NanocodeError::AgentStopped))
                    .map(|_| ());
                let failed = outcome.is_err();
                if let Some(completed) = notice.completed {
                    let _ = completed.send(outcome);
                }
                if failed {
                    break;
                }
            }
        });
        Some(installed)
    }

    pub(crate) fn unregister(&self, session_id: &str) {
        self.pool.code_mode_executors().forget(session_id);
        remove_key(&self.agents, session_id);
        remove_key(&self.folded, session_id);
        remove_key(&self.code_mode_hosts, session_id);
    }

    pub(crate) fn initial_notice(
        self: &Arc<Self>,
        session_id: &str,
        parent_session_id: Option<&str>,
    ) -> Option<String> {
        self.activate();
        if self
            .code_mode_hosts
            .read(|h| host_configured(h, session_id, parent_session_id))
        {
            None
        } else {
            self.summary()
        }
    }

    fn status_summary(&self) -> String {
        self.summary().unwrap_or_else(|| NO_RUNNERS.to_owned())
    }

    pub(crate) fn initial_notice_committed(&self, agent: &crate::Agent, text: String) {
        let weak = agent.downgrade();
        self.folded.update(|folded| {
            folded.insert(agent.session_id().to_owned(), (weak.clone(), text.clone()));
        });
    }

    pub(crate) fn code_mode_host(&self, session_id: &str, configured: bool) {
        if self.code_mode_hosts.read(|h| {
            h.get(session_id)
                .map_or(!configured && h.is_empty(), |k| *k == configured)
        }) {
            return;
        }
        self.code_mode_hosts.update(|h| {
            h.insert(session_id.to_owned(), configured);
        });
    }

    pub(crate) async fn register(
        self: &Arc<Self>,
        agent: &crate::Agent,
        await_initial: bool,
    ) -> nanocode_agent_core::Result<()> {
        let sid = agent.session_id();
        let parent = agent.session().lineage.parent_session_id.clone();
        if self
            .code_mode_hosts
            .read(|h| host_configured(h, sid, parent.as_deref()))
            && self
                .code_mode_hosts
                .try_update(|h| {
                    host_configured(h, sid, parent.as_deref()).then(|| {
                        h.insert(sid.to_owned(), true);
                    })
                })
                .is_some()
        {
            return Ok(());
        }
        self.activate();
        if !agent.capabilities().developer_messages {
            return Ok(());
        }
        let weak = agent.downgrade();
        let listens =
            |agents: &Map<String, Listener>| agents.get(sid).is_some_and(Listener::listens);
        if self.agents.read(listens) {
            return Ok(());
        }
        if self
            .agents
            .try_update(|agents| {
                if listens(agents) {
                    return None;
                }
                agents.insert(
                    sid.to_owned(),
                    Listener {
                        agent: weak.clone(),
                        notices: None,
                    },
                );
                if agents.len().is_power_of_two() {
                    agents.retain(|_, l| l.listens());
                }
                Some(())
            })
            .is_none()
        {
            return Ok(());
        }
        let folded = self
            .folded
            .read(|f| f.contains_key(sid))
            .then(|| {
                self.folded
                    .update(|f| f.remove(sid).filter(|(a, _)| a.is_live()).map(|(_, t)| t))
            })
            .flatten();
        let folded_initial = folded.is_some();
        let text = match (folded, self.summary()) {
            (Some(folded), Some(summary)) if folded == summary => None,
            (Some(_), None) => Some(NO_RUNNERS.to_owned()),
            (_, summary) => summary,
        };
        let Some(text) = text else { return Ok(()) };
        let awaited = await_initial && !folded_initial;
        let (completed, result) = oneshot::channel();
        self.notices(sid)
            .ok_or(crate::NanocodeError::AgentStopped)?
            .send(Notice {
                text,
                prefix: Some(NOTICE_PREFIX.to_owned()),
                completed: awaited.then_some(completed),
            })
            .map_err(|_| crate::NanocodeError::AgentStopped)?;
        if awaited {
            result
                .await
                .map_err(|_| crate::NanocodeError::AgentStopped)?
        } else {
            Ok(())
        }
    }
}
