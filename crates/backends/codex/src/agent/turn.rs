use super::*;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) struct TurnKey(pub(super) u64);

pub(super) struct PromptCommand {
    pub(super) key: TurnKey,
    pub(super) prompt: Prompt,
    pub(super) carried_steers: Vec<(String, Prompt)>,
    pub(super) execution_operation: Option<ExecutionOperation>,
    pub(super) cancel_on_admission: bool,
    pub(super) thinking: Option<Thinking>,
    pub(super) service_tier: Option<ServiceTier>,
    pub(super) parent: Option<nanocode_trace::Span>,
    pub(super) events: EventSink,
    pub(super) result: oneshot::Sender<Result<TurnResult>>,
}

pub(super) enum ControlAction {
    Steer {
        key: TurnKey,
        id: Option<String>,
        prompt: Prompt,
    },
    Cancel(TurnKey),
    CancelActive,
    Preconnect,
    SetModel(Model),
    SetThinking(Thinking),
    SetAutoCompactTokenLimit(Option<u64>),
    SetCompactionThinking(Option<Thinking>),
    SetServiceTier(ServiceTier),
    Compact {
        parent: Option<nanocode_trace::Span>,
        instructions: Option<String>,
    },
}

pub(super) enum Command {
    Prompt {
        turn: Box<PromptCommand>,
        accepted: Option<oneshot::Sender<Result<String>>>,
    },
    RoutePrompt {
        turn: Box<PromptCommand>,
        request_id: Option<String>,
        route_result: oneshot::Sender<Result<PromptRouteKind>>,
    },
    Control {
        action: ControlAction,
        result: oneshot::Sender<Result<()>>,
    },
    WithdrawSteer {
        key: TurnKey,
        id: String,
        result: oneshot::Sender<Result<bool>>,
    },
    Fork {
        origin: crate::Origin,
        point: ForkFrom,
        session_id: SessionId,
        policy: Option<Arc<dyn execution::ExecutionPolicy>>,
        result: oneshot::Sender<Result<(Agent, AgentEvents)>>,
    },
    ChildSnapshot {
        result: oneshot::Sender<Result<ChildState>>,
    },
    Spawn {
        restore: Option<Box<ChildState>>,
        options: SpawnOptions,
        host_context: Option<Arc<str>>,
        result: oneshot::Sender<Result<(Agent, AgentEvents)>>,
    },
    SpawnBatch {
        count: usize,
        observer: Option<Arc<SpawnObserver>>,
        host_context: Option<Arc<str>>,
        result: oneshot::Sender<Result<Vec<(Agent, AgentEvents)>>>,
    },
    AppendDeveloperMessage {
        text: String,
        result: DeveloperMessageResult,
    },
    Context {
        result: oneshot::Sender<Result<AgentSessionContext>>,
    },
    SideQuestion {
        question: String,
        result: oneshot::Sender<Result<nanocode_agent_core::SideAnswer>>,
    },
    GenerateTitle {
        content: String,
        model: Model,
        thinking: Thinking,
        result: oneshot::Sender<Result<Option<String>>>,
    },
    Shutdown,
}

pub(super) enum DeveloperMessageResult {
    Context(oneshot::Sender<Result<AgentSessionContext>>),
    Notice {
        prefix: Option<String>,
        result: oneshot::Sender<Result<bool>>,
    },
}

impl DeveloperMessageResult {
    pub(super) fn prefix(&self) -> Option<&str> {
        match self {
            Self::Context(_) => None,
            Self::Notice { prefix, .. } => prefix.as_deref(),
        }
    }

    pub(super) fn fail(self, error: NanocodeError) {
        match self {
            Self::Context(result) => drop(result.send(Err(error))),
            Self::Notice { result, .. } => drop(result.send(Err(error))),
        }
    }

    pub(super) fn skip(self) {
        if let Self::Notice { result, .. } = self {
            drop(result.send(Ok(false)));
        }
    }
}

pub(super) enum ForkFrom {
    Latest,
    Live(Arc<CommittedSession>),
    Snapshot(Box<SessionSnapshot>),
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum OperationKind {
    Caller,
    Automatic,
    Admitted,
    AdmittedCaller,
    Recovered,
}

#[derive(Clone)]
pub(super) struct ExecutionOperation {
    pub(super) id: String,
    pub(super) kind: OperationKind,
}

impl ExecutionOperation {
    pub(super) const fn new(kind: OperationKind, id: String) -> Self {
        Self { id, kind }
    }

    pub(super) fn admitted(id: String, caller: bool) -> Self {
        Self::new(
            if caller {
                OperationKind::AdmittedCaller
            } else {
                OperationKind::Admitted
            },
            id,
        )
    }

    pub(super) fn into_id(self) -> String {
        self.id
    }

    pub(super) fn id(&self) -> &str {
        &self.id
    }

    pub(super) const fn is_recovered(&self) -> bool {
        matches!(self.kind, OperationKind::Recovered)
    }

    pub(super) const fn is_caller(&self) -> bool {
        matches!(
            self.kind,
            OperationKind::Caller | OperationKind::AdmittedCaller
        )
    }

    pub(super) const fn survives_shutdown(&self) -> bool {
        matches!(
            self.kind,
            OperationKind::Caller | OperationKind::AdmittedCaller | OperationKind::Recovered
        )
    }
}

pub(super) enum PromptRouteKind {
    Started { request_id: Option<String> },
    Steered,
}

pub(super) enum QueuedState {
    Pending,
    Cancelled { committed: bool },
    Stopped { operation_id: String },
}

pub(super) struct QueuedTurn {
    pub(super) turn: PromptCommand,
    pub(super) state: QueuedState,
}
