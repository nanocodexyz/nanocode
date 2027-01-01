use super::{
    capacity::{Acquire, Capacity, TurnCapacity, Waiter},
    model::{
        AgentContext, AgentId, AgentMessage, MessageDisposition, MessageId, MessagePriority,
        MessagePurpose, MessageSender,
    },
    platform::{self, Task, TaskError},
    runtime::{
        DelegationChange, Hibernated, Registry, RegistryFuture, completion_instructions,
        completion_reminder, follow_up_reminder,
    },
};
use nanocode_agent_core::input::Prompt;
use nanocode_agent_core::{
    Agent, NanocodeError, PromptRequest, Result as AgentResult, SessionCheckpoint, TurnControl,
    TurnResult, TurnUsage,
};
use nanocode_sync::{Atom, Signal, mpsc, oneshot};
use nanocode_trace::Instrument;
use std::{
    collections::{BTreeSet, VecDeque},
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

const COMMAND_CAPACITY: usize = 8;
const SUBMITTED_GRACE: std::time::Duration = std::time::Duration::from_secs(15);
const STOPPED_BEFORE_RESPONDING: &str = "subagent harness stopped before responding";

#[derive(Clone)]
pub(super) struct HarnessHandle {
    commands: mpsc::Sender<Box<HarnessCommand>>,
    deferred: mpsc::UnboundedSender<Box<DeliveryCommand>>,
    urgent: mpsc::UnboundedSender<Box<DeliveryCommand>>,
    side_questions: Arc<AtomicUsize>,
    closing: Arc<Signal>,
    turn: Arc<Atom<Option<TurnControl>>>,
}

pub(super) struct SideQuestionLease(Arc<AtomicUsize>);

impl Drop for SideQuestionLease {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

struct DeliveryCommand {
    message: AgentMessage,
    committed: Option<oneshot::Receiver<()>>,
    restored: bool,
    response: oneshot::Sender<std::io::Result<MessageDisposition>>,
}

impl DeliveryCommand {
    async fn wait_for_commit(&mut self) -> bool {
        match self.committed.take() {
            Some(committed) => committed.await.is_ok(),
            None => true,
        }
    }
}

pub(super) struct EnqueuedDelivery {
    committed: oneshot::Sender<()>,
    response: oneshot::Receiver<std::io::Result<MessageDisposition>>,
}

impl EnqueuedDelivery {
    pub(super) async fn release(self) -> std::io::Result<MessageDisposition> {
        self.committed
            .send(())
            .map_err(|_| std::io::Error::other("subagent harness stopped before delivery"))?;
        self.response
            .await
            .map_err(|_| std::io::Error::other(STOPPED_BEFORE_RESPONDING))?
    }
}

enum HarnessCommand {
    Snapshot(oneshot::Sender<std::io::Result<SessionCheckpoint>>),
    Agent(oneshot::Sender<std::io::Result<Agent>>),
    Start {
        prompt: String,
        capacity: TurnCapacity,
        response: oneshot::Sender<std::io::Result<()>>,
    },
    Interrupt(oneshot::Sender<std::io::Result<()>>),
    Submitted,
    Close(oneshot::Sender<std::io::Result<()>>),
    Resume {
        hibernated: Hibernated,
        capacity: TurnCapacity,
        interrupted: bool,
        response: oneshot::Sender<std::io::Result<()>>,
    },
    Follow {
        capacity: TurnCapacity,
        response: oneshot::Sender<std::io::Result<bool>>,
    },
}

struct Harness {
    root_session_id: String,
    id: AgentId,
    context: Option<AgentContext>,
    agent: Option<Agent>,
    active: Option<ActiveTurn>,
    commands: mpsc::Receiver<Box<HarnessCommand>>,
    deferred: mpsc::UnboundedReceiver<Box<DeliveryCommand>>,
    urgent: mpsc::UnboundedReceiver<Box<DeliveryCommand>>,
    pending_deferred: VecDeque<AgentMessage>,
    pending_urgent: VecDeque<AgentMessage>,
    output_schema: String,
    contract: Contract,
    capacity: Capacity,
    waiting: Option<Acquire>,
    registry: Weak<Registry>,
    parked: u64,
    submitted: Option<nanocode_platform::Instant>,
    closing: Arc<Signal>,
    carried: BTreeSet<MessageId>,
    turn: Arc<Atom<Option<TurnControl>>>,
    facts_after: AtomicU64,
}

#[derive(Clone, Copy)]
pub(crate) enum Delivery<'a> {
    Task,
    Messages(&'a [AgentMessage]),
    Follow(&'a (String, serde_json::Value)),
}

impl Delivery<'_> {
    pub(crate) fn request_id(self, session_id: &str) -> String {
        match self {
            Self::Task => format!("subagent-task:{session_id}"),
            Self::Messages(messages) => {
                let ids = messages
                    .iter()
                    .map(|m| m.id.to_string())
                    .collect::<Vec<_>>()
                    .join("-");
                format!("subagent-messages:{session_id}:{ids}")
            }
            Self::Follow((request_id, _)) => request_id.clone(),
        }
    }

    pub(crate) fn carried(request_id: &str, session_id: &str) -> Vec<MessageId> {
        let Some(ids) = request_id
            .strip_prefix("subagent-messages:")
            .and_then(|rest| rest.strip_prefix(session_id))
            .and_then(|rest| rest.strip_prefix(':'))
        else {
            return Vec::new();
        };
        ids.split('-')
            .map_while(|id| id.parse().ok().map(MessageId::new))
            .collect()
    }
}

pub(crate) fn delivers(request_id: &str, session_id: &str) -> Vec<MessageId> {
    let steered = request_id
        .strip_prefix("subagent-steer:")
        .and_then(|rest| rest.strip_prefix(session_id))
        .and_then(|rest| rest.strip_prefix(':'))
        .and_then(|id| id.parse().ok());
    match steered {
        Some(id) => vec![MessageId::new(id)],
        None => Delivery::carried(request_id, session_id),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Started {
    Prompt,
    RecoveryOnly,
}

pub(super) enum Contract {
    Pending { assignment: Option<String> },
    Delivered,
}

struct ActiveTurn {
    request: Option<String>,
    control: TurnControl,
    result: Task<AgentResult<TurnResult>>,
    _capacity: TurnCapacity,
}

enum HarnessEvent {
    Command(Option<Box<HarnessCommand>>),
    Deferred(Option<Box<DeliveryCommand>>),
    Urgent(Option<Box<DeliveryCommand>>),
    CapacityAcquired(TurnCapacity),
    TurnFinished(Result<AgentResult<TurnResult>, TaskError>),
    Parked(u64),
    SubmittedGrace,
}

impl HarnessHandle {
    async fn ask<R>(
        &self,
        make: impl FnOnce(oneshot::Sender<std::io::Result<R>>) -> HarnessCommand,
        dropped: &'static str,
    ) -> std::io::Result<R> {
        let (response, result) = oneshot::channel();
        self.commands
            .send(Box::new(make(response)))
            .await
            .map_err(|_| std::io::Error::other("subagent harness is closed"))?;
        result.await.map_err(|_| std::io::Error::other(dropped))?
    }

    pub(super) async fn snapshot(&self) -> std::io::Result<SessionCheckpoint> {
        self.ask(HarnessCommand::Snapshot, "subagent snapshot interrupted")
            .await
    }

    pub(super) fn lease_side_question(&self) -> SideQuestionLease {
        self.side_questions.fetch_add(1, Ordering::SeqCst);
        SideQuestionLease(Arc::clone(&self.side_questions))
    }

    pub(super) fn answering_side_questions(&self) -> bool {
        self.side_questions.load(Ordering::SeqCst) > 0
    }

    pub(super) async fn agent(&self) -> std::io::Result<Agent> {
        self.ask(HarnessCommand::Agent, STOPPED_BEFORE_RESPONDING)
            .await
    }

    pub(super) async fn start(
        &self,
        prompt: String,
        capacity: TurnCapacity,
    ) -> std::io::Result<()> {
        self.ask(
            |response| HarnessCommand::Start {
                prompt,
                capacity,
                response,
            },
            STOPPED_BEFORE_RESPONDING,
        )
        .await
    }

    pub(super) fn submitted(&self) {
        drop(self.commands.try_send(Box::new(HarnessCommand::Submitted)));
    }

    pub(super) async fn end_after_tools(&self) {
        let Some(control) = self.turn.read(Option::clone) else {
            return;
        };
        if let Err(error) = control.end_after_tools().await {
            nanocode_trace::debug!(%error, "a subagent turn with a durable result runs until its grace ends");
        }
    }

    pub(super) async fn interrupt(&self) -> std::io::Result<()> {
        self.ask(HarnessCommand::Interrupt, STOPPED_BEFORE_RESPONDING)
            .await
    }

    pub(super) async fn close(&self) -> std::io::Result<()> {
        self.ask(HarnessCommand::Close, STOPPED_BEFORE_RESPONDING)
            .await
    }

    pub(super) fn begin_close(&self) {
        self.closing.fire();
    }

    pub(super) async fn resume(
        &self,
        hibernated: Hibernated,
        capacity: TurnCapacity,
        interrupted: bool,
    ) -> std::io::Result<()> {
        self.ask(
            |response| HarnessCommand::Resume {
                hibernated,
                capacity,
                interrupted,
                response,
            },
            STOPPED_BEFORE_RESPONDING,
        )
        .await
    }

    pub(super) async fn follow(&self, capacity: TurnCapacity) -> std::io::Result<bool> {
        self.ask(
            |response| HarnessCommand::Follow { capacity, response },
            STOPPED_BEFORE_RESPONDING,
        )
        .await
    }

    pub(super) fn enqueue_delivery(
        &self,
        message: AgentMessage,
    ) -> std::io::Result<EnqueuedDelivery> {
        let (response, result) = oneshot::channel();
        let (committed, wait_for_commit) = oneshot::channel();
        self.send_delivery(DeliveryCommand {
            message,
            committed: Some(wait_for_commit),
            restored: false,
            response,
        })?;
        Ok(EnqueuedDelivery {
            committed,
            response: result,
        })
    }

    pub(super) async fn redeliver(
        &self,
        message: AgentMessage,
    ) -> std::io::Result<MessageDisposition> {
        let (response, result) = oneshot::channel();
        self.send_delivery(DeliveryCommand {
            message,
            committed: None,
            restored: true,
            response,
        })?;
        result
            .await
            .map_err(|_| std::io::Error::other(STOPPED_BEFORE_RESPONDING))?
    }

    fn send_delivery(&self, command: DeliveryCommand) -> std::io::Result<()> {
        let sender = match command.message.priority {
            MessagePriority::Deferred => &self.deferred,
            MessagePriority::Urgent => &self.urgent,
        };
        sender
            .send(Box::new(command))
            .map_err(|_| std::io::Error::other("subagent harness is closed"))
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn(
    root_session_id: String,
    id: AgentId,
    context: Option<AgentContext>,
    agent: Agent,
    capacity: Capacity,
    registry: Weak<Registry>,
    output_schema: String,
    contract: Contract,
) -> (HarnessHandle, Task<()>) {
    let (commands, receiver) = mpsc::channel(COMMAND_CAPACITY);
    let (deferred, deferred_receiver) = mpsc::unbounded_channel();
    let (urgent, urgent_receiver) = mpsc::unbounded_channel();
    let closing = Arc::new(Signal::new());
    let turn = Arc::new(Atom::new(None));
    let handle = HarnessHandle {
        commands,
        deferred,
        urgent,
        side_questions: Arc::new(AtomicUsize::new(0)),
        closing: Arc::clone(&closing),
        turn: Arc::clone(&turn),
    };
    let span = nanocode_trace::info_span!(
        "subagent.harness",
        session.root_id = root_session_id.as_str(),
        session.id = agent.session_id()
    );
    let task = platform::spawn(
        Harness {
            root_session_id,
            id,
            context,
            agent: Some(agent),
            active: None,
            commands: receiver,
            deferred: deferred_receiver,
            urgent: urgent_receiver,
            pending_deferred: VecDeque::new(),
            carried: BTreeSet::new(),
            pending_urgent: VecDeque::new(),
            output_schema,
            contract,
            capacity,
            waiting: None,
            registry,
            parked: 0,
            submitted: None,
            closing,
            turn,
            facts_after: AtomicU64::new(0),
        }
        .run()
        .instrument(span),
    );
    (handle, task)
}

impl Harness {
    fn live_agent(&self) -> std::io::Result<&Agent> {
        self.agent
            .as_ref()
            .ok_or_else(|| std::io::Error::other(format!("agent {} is closed", self.id)))
    }

    fn live_registry(&self) -> std::io::Result<Arc<Registry>> {
        self.registry
            .upgrade()
            .ok_or_else(|| std::io::Error::other("subagent runtime is closed"))
    }

    fn wrap_prompt(&self, prompt: Prompt) -> Prompt {
        match &self.context {
            Some(context) => context.prompt(prompt),
            None => prompt,
        }
    }

    fn activate(
        &mut self,
        request: Option<String>,
        turn: nanocode_agent_core::Turn,
        capacity: TurnCapacity,
    ) {
        let control = turn.control();
        self.turn.set(Some(control.clone()));
        self.active = Some(ActiveTurn {
            request,
            control,
            result: platform::spawn(turn.result()),
            _capacity: capacity,
        });
    }

    fn take_active(&mut self) -> Option<ActiveTurn> {
        self.turn.set(None);
        self.active.take()
    }

    async fn run(mut self) {
        loop {
            match self.next_event().await {
                HarnessEvent::Command(Some(command)) => {
                    if self.handle(*command).await {
                        break;
                    }
                }
                HarnessEvent::Command(None) => {
                    self.fail_pending("subagent harness stopped").await;
                    drop(self.close().await);
                    break;
                }
                HarnessEvent::Deferred(Some(cmd)) => {
                    self.accept_delivery(*cmd, MessagePriority::Deferred).await;
                }
                HarnessEvent::Urgent(Some(cmd)) => {
                    self.accept_delivery(*cmd, MessagePriority::Urgent).await;
                }
                HarnessEvent::Deferred(None) | HarnessEvent::Urgent(None) => {}
                HarnessEvent::CapacityAcquired(capacity) => {
                    self.waiting = None;
                    self.start_pending(Some(capacity)).await;
                }
                HarnessEvent::TurnFinished(result) => self.turn_finished(result).await,
                HarnessEvent::SubmittedGrace => self.end_submitted_turn().await,
                HarnessEvent::Parked(entries) => {
                    self.parked = entries;
                    if self.hibernate().await {
                        break;
                    }
                }
            }
        }
        self.turn.set(None);
    }

    async fn hibernate(&mut self) -> bool {
        let channels_busy =
            || !self.deferred.is_empty() || !self.urgent.is_empty() || !self.commands.is_empty();
        if channels_busy() {
            return false;
        }
        let (Some(registry), Some(agent)) = (self.registry.upgrade(), self.agent.clone()) else {
            return false;
        };
        let Some(lock) = registry
            .begin_hibernation(&self.root_session_id, self.id)
            .await
        else {
            return false;
        };
        if channels_busy() {
            return false;
        }
        let Some(stored) = registry.hibernation_runtime(&self.root_session_id, self.id) else {
            return false;
        };
        let Ok(Some(call)) = agent.park().await else {
            return false;
        };
        let Some(mut active) = self.take_active() else {
            return false;
        };
        drop((&mut active.result).await);
        drop(active);
        self.agent = None;
        drop(agent);
        registry
            .hibernated(
                &self.root_session_id,
                self.id,
                stored,
                Hibernated {
                    call,
                    capacity: None,
                    urgent: std::mem::take(&mut self.pending_urgent),
                    deferred: std::mem::take(&mut self.pending_deferred),
                },
                lock,
            )
            .await;
        true
    }

    async fn resume(
        &mut self,
        hibernated: Hibernated,
        capacity: TurnCapacity,
        interrupted: bool,
    ) -> std::io::Result<()> {
        self.pending_urgent = hibernated.urgent;
        self.pending_deferred = hibernated.deferred;
        let interrupted = interrupted
            || match self.registry.upgrade() {
                Some(reg) => reg.turn_interrupted(&self.root_session_id, self.id).await,
                None => false,
            };
        let resumed = self
            .resume_turn((!interrupted).then_some(hibernated.call), capacity)
            .await;
        if let Err(error) = &resumed {
            self.publish_turn_result(Ok(Err(NanocodeError::InvalidRequest(format!(
                "agent {} could not wake: {error}",
                self.id
            )))))
            .await;
            self.start_pending(None).await;
            return resumed;
        }
        if interrupted {
            self.drain_interrupted().await;
            return self.stop_active().await;
        }
        resumed
    }

    async fn drain_interrupted(&mut self) {
        self.reject_waiting_deliveries("message rejected by agent interruption")
            .await;
        self.fail_pending("message cancelled by agent interruption")
            .await;
    }

    async fn resume_turn(
        &mut self,
        call: Option<Arc<dyn nanocode_agent_core::backend::ParkedCall>>,
        capacity: TurnCapacity,
    ) -> std::io::Result<()> {
        let registry = self.live_registry()?;
        let agent = self.live_agent()?;
        let session_id = agent.session_id().to_owned();
        let (id, input) = registry
            .pending_turn(&self.root_session_id, self.id, &session_id)
            .await?
            .ok_or_else(|| std::io::Error::other("the hibernated turn is not pending"))?;
        let recovered = agent
            .decode_durable_prompt(input)
            .map_err(std::io::Error::other)?;
        if let Some(call) = call {
            agent.unpark(call);
        }
        let turn = agent
            .prompt(PromptRequest::new(recovered).request_id(id.clone()))
            .await
            .map_err(std::io::Error::other)?;
        self.carry(&id, &session_id).await;
        self.contract = Contract::Delivered;
        self.activate(Some(id), turn, capacity);
        Ok(())
    }

    async fn follow(&mut self, capacity: TurnCapacity) -> std::io::Result<bool> {
        if self.active.is_some() || self.closing.is_fired() {
            return Ok(false);
        }
        let (Some(registry), Some(agent)) = (self.registry.upgrade(), self.agent.as_ref()) else {
            return Ok(false);
        };
        let session_id = agent.session_id().to_owned();
        let Some(Some(pending)) = registry
            .remote_pending_turn(&self.root_session_id, self.id, &session_id)
            .await
        else {
            return Ok(false);
        };
        self.start_turn(String::new(), capacity, false, Delivery::Follow(&pending))
            .await?;
        Ok(true)
    }

    async fn next_event(&mut self) -> HarnessEvent {
        let Some(active) = self.active.as_mut() else {
            self.submitted = None;
            if self.pending_deferred.is_empty() && self.pending_urgent.is_empty() {
                return nanocode_sync::select! {
                    command = self.commands.recv() => HarnessEvent::Command(command),
                    urgent = self.urgent.recv() => HarnessEvent::Urgent(urgent),
                    deferred = self.deferred.recv() => HarnessEvent::Deferred(deferred),
                };
            }
            let waiting = self
                .waiting
                .get_or_insert_with(|| self.capacity.acquire(Waiter::Resident));
            return nanocode_sync::select! {
                command = self.commands.recv() => HarnessEvent::Command(command),
                urgent = self.urgent.recv() => HarnessEvent::Urgent(urgent),
                deferred = self.deferred.recv() => HarnessEvent::Deferred(deferred),
                capacity = waiting => HarnessEvent::CapacityAcquired(capacity),
            };
        };
        let parked = match (&self.agent, self.registry.upgrade()) {
            (Some(agent), Some(reg)) if reg.hibernates() => Some(agent.parked(self.parked)),
            _ => None,
        };
        let parked = async {
            match parked {
                Some(parked) => parked.await,
                None => std::future::pending().await,
            }
        };
        let submitted = self.submitted;
        let grace = async move {
            match submitted {
                Some(deadline) => nanocode_platform::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        };
        nanocode_sync::select! {
            command = self.commands.recv() => HarnessEvent::Command(command),
            urgent = self.urgent.recv() => HarnessEvent::Urgent(urgent),
            result = &mut active.result => HarnessEvent::TurnFinished(result),
            deferred = self.deferred.recv() => HarnessEvent::Deferred(deferred),
            entries = parked => HarnessEvent::Parked(entries),
            () = grace => HarnessEvent::SubmittedGrace,
        }
    }

    async fn handle(&mut self, command: HarnessCommand) -> bool {
        match command {
            HarnessCommand::Snapshot(response) => {
                let result = match &self.agent {
                    Some(agent) => agent.checkpoint().await.map_err(std::io::Error::other),
                    None => Err(std::io::Error::other("subagent runtime is unloaded")),
                };
                let _ = response.send(result);
            }
            HarnessCommand::Agent(response) => {
                let _ = response.send(self.live_agent().cloned());
            }
            HarnessCommand::Start {
                prompt,
                capacity,
                response,
            } => {
                let started = self
                    .start_turn(prompt, capacity, false, Delivery::Task)
                    .await;
                let _ = response.send(started.and_then(|s| match s {
                    Started::Prompt => Ok(()),
                    Started::RecoveryOnly => Err(std::io::Error::other(format!(
                        "agent {} resumed a recovered turn that does not take the prompt",
                        self.id
                    ))),
                }));
            }
            HarnessCommand::Interrupt(response) => {
                self.drain_interrupted().await;
                let _ = response.send(self.stop_active().await);
            }
            HarnessCommand::Submitted => {
                if self.active.is_some() {
                    self.submitted
                        .get_or_insert_with(|| nanocode_platform::now() + SUBMITTED_GRACE);
                }
            }
            HarnessCommand::Close(response) => {
                self.reject_waiting_deliveries("message rejected because the agent closed")
                    .await;
                self.fail_pending("message cancelled because the agent closed")
                    .await;
                let _ = response.send(self.close().await);
                return true;
            }
            HarnessCommand::Resume {
                hibernated,
                capacity,
                interrupted,
                response,
            } => {
                let _ = response.send(self.resume(hibernated, capacity, interrupted).await);
            }
            HarnessCommand::Follow { capacity, response } => {
                let _ = response.send(self.follow(capacity).await);
            }
        }
        false
    }

    #[inline(never)]
    fn accept_delivery<'a>(
        &'a mut self,
        mut command: DeliveryCommand,
        priority: MessagePriority,
    ) -> RegistryFuture<'a, ()> {
        Box::pin(async move {
            if !command.wait_for_commit().await {
                return;
            }
            if self.carried.contains(&command.message.id) {
                self.admit_carried(command.message.id, command.response)
                    .await;
                return;
            }
            let steer = if priority == MessagePriority::Urgent && self.active.is_some() {
                match self.registry.upgrade() {
                    Some(reg) => reg.begin_turn_steer(&self.root_session_id, self.id).await,
                    None => None,
                }
            } else {
                None
            };
            if let Some(steer) = steer {
                let delegation = self.begin_delegation(command.message.id).await;
                let prompt = Prompt::new(format!(
                    "{}\n\n{}",
                    command.message.prompt(),
                    completion_reminder()
                ))
                .with_instruction_revision(steer.revision());
                let id = self
                    .agent
                    .as_ref()
                    .map(|a| format!("subagent-steer:{}:{}", a.session_id(), command.message.id))
                    .unwrap_or_default();
                let logged = match self.registry.upgrade() {
                    Some(reg) => self.log_steer(&reg, &command.message, &prompt).await,
                    None => Ok(()),
                };
                let result = match logged {
                    Ok(()) => {
                        self.active
                            .as_ref()
                            .expect("steering requires an active turn")
                            .control
                            .steer_with_id(id, prompt)
                            .await
                    }
                    Err(error) => Err(NanocodeError::InvalidRequest(error.to_string())),
                };
                if let Some(reg) = self.registry.upgrade() {
                    reg.finish_turn_steer(&self.root_session_id, steer, result.is_ok())
                        .await;
                }
                match result {
                    Ok(()) => {
                        self.carried.insert(command.message.id);
                        self.admit(
                            command.message.id,
                            command.response,
                            MessageDisposition::Steered,
                        )
                        .await;
                        return;
                    }
                    Err(NanocodeError::TurnNotSteerable | NanocodeError::TurnStopped) => {
                        self.rollback_delegation(delegation).await;
                    }
                    Err(error) => {
                        self.rollback_delegation(delegation).await;
                        self.reject(
                            command,
                            format!("could not urgently message agent {}: {error}", self.id),
                        )
                        .await;
                        return;
                    }
                }
            }

            if self.active.is_none()
                && self.pending_deferred.is_empty()
                && self.pending_urgent.is_empty()
                && let Ok(capacity) = self.capacity.reserve()
            {
                let delegation = self.begin_delegation(command.message.id).await;
                let peers = from_peers(std::slice::from_ref(&command.message));
                match self
                    .start_turn(
                        command.message.prompt(),
                        capacity,
                        peers,
                        Delivery::Messages(std::slice::from_ref(&command.message)),
                    )
                    .await
                {
                    Ok(Started::Prompt) => {
                        self.admit(
                            command.message.id,
                            command.response,
                            MessageDisposition::Started,
                        )
                        .await;
                    }
                    Ok(Started::RecoveryOnly) if self.carried.contains(&command.message.id) => {
                        self.admit(
                            command.message.id,
                            command.response,
                            MessageDisposition::Started,
                        )
                        .await;
                    }
                    Ok(Started::RecoveryOnly) if resumes(&command.message) => {
                        self.rollback_delegation(delegation).await;
                        self.admit(
                            command.message.id,
                            command.response,
                            MessageDisposition::Started,
                        )
                        .await;
                    }
                    Ok(Started::RecoveryOnly) => {
                        self.rollback_delegation(delegation).await;
                        self.queue_delivery(command, priority).await;
                    }
                    Err(error) => {
                        self.rollback_delegation(delegation).await;
                        self.reject(command, error.to_string()).await;
                    }
                }
                return;
            }
            self.queue_delivery(command, priority).await;
        })
    }

    async fn queue_delivery(&mut self, command: DeliveryCommand, priority: MessagePriority) {
        if self.carried.contains(&command.message.id) {
            self.admit_carried(command.message.id, command.response)
                .await;
            return;
        }
        let id = command.message.id;
        match priority {
            MessagePriority::Deferred => self.pending_deferred.push_back(command.message),
            MessagePriority::Urgent => self.pending_urgent.push_back(command.message),
        }
        self.admit(id, command.response, MessageDisposition::Queued)
            .await;
    }

    async fn start_pending(&mut self, mut granted: Option<TurnCapacity>) {
        while self.active.is_none() {
            if self.pending_urgent.is_empty() && self.pending_deferred.is_empty() {
                return;
            }
            let capacity = match granted.take() {
                Some(capacity) => capacity,
                None => match self.capacity.reserve() {
                    Ok(capacity) => capacity,
                    Err(_) => return,
                },
            };
            self.waiting = None;
            let batch = self.take_pending_batch();
            let delegation = self.begin_delegation(batch[0].id).await;
            let prompt = batch
                .iter()
                .map(AgentMessage::prompt)
                .collect::<Vec<_>>()
                .join("\n\n");
            match self
                .start_turn(
                    prompt,
                    capacity,
                    from_peers(&batch),
                    Delivery::Messages(&batch),
                )
                .await
            {
                Ok(Started::RecoveryOnly) => {
                    if !self.carried.contains(&batch[0].id) {
                        self.rollback_delegation(delegation).await;
                    }
                    let (resumed, batch): (Vec<_>, Vec<_>) = batch.into_iter().partition(resumes);
                    for message in &resumed {
                        self.delivered(message.id).await;
                    }
                    for message in batch.into_iter().rev() {
                        if self.carried.contains(&message.id) {
                            self.delivered(message.id).await;
                            continue;
                        }
                        match message.priority {
                            MessagePriority::Deferred => self.pending_deferred.push_front(message),
                            MessagePriority::Urgent => self.pending_urgent.push_front(message),
                        }
                    }
                }
                Ok(Started::Prompt) => {
                    for message in &batch {
                        self.delivered(message.id).await;
                    }
                }
                Err(error) => {
                    self.rollback_delegation(delegation).await;
                    for message in &batch {
                        self.publish_message_failure(message.id, error.to_string())
                            .await;
                    }
                }
            }
        }
    }

    fn take_pending_batch(&mut self) -> Vec<AgentMessage> {
        let mut batch = Vec::new();
        while let Some(front) = self
            .pending_urgent
            .front()
            .or_else(|| self.pending_deferred.front())
        {
            let delegates = front.purpose == MessagePurpose::Delegate;
            if delegates && !batch.is_empty() {
                break;
            }
            let message = self
                .pending_urgent
                .pop_front()
                .or_else(|| self.pending_deferred.pop_front())
                .expect("a pending message should still exist");
            batch.push(message);
            if delegates {
                break;
            }
        }
        batch
    }

    async fn fail_pending(&mut self, reason: &str) {
        let pending: Vec<_> = self
            .pending_urgent
            .drain(..)
            .chain(self.pending_deferred.drain(..))
            .map(|m| m.id)
            .collect();
        for id in pending {
            self.publish_message_failure(id, reason.to_owned()).await;
        }
    }

    async fn reject_waiting_deliveries(&mut self, reason: &str) {
        while let Ok(cmd) = self.urgent.try_recv() {
            self.reject(*cmd, reason.to_owned()).await;
        }
        while let Ok(cmd) = self.deferred.try_recv() {
            self.reject(*cmd, reason.to_owned()).await;
        }
    }

    async fn reject(&self, mut command: DeliveryCommand, reason: String) {
        if !command.wait_for_commit().await {
            return;
        }
        if !command.restored
            && let Some(reg) = self.registry.upgrade()
        {
            let to = self
                .agent
                .as_ref()
                .map(|a| a.session_id().to_owned())
                .unwrap_or_default();
            reg.message_rejected(&self.root_session_id, command.message.id, &to)
                .await;
        }
        let _ = command.response.send(Err(std::io::Error::other(reason)));
    }

    async fn publish_message_failure(&self, id: MessageId, error: String) {
        if let Some(reg) = self.registry.upgrade() {
            if let Some(agent) = &self.agent {
                reg.facts_dropped(&self.root_session_id, id, agent.session_id())
                    .await;
            }
            reg.message_failed(&self.root_session_id, id, error).await;
        }
    }

    async fn admit(
        &self,
        id: MessageId,
        response: oneshot::Sender<std::io::Result<MessageDisposition>>,
        disposition: MessageDisposition,
    ) {
        let Some(reg) = self.registry.upgrade() else {
            let _ = response.send(Err(std::io::Error::other(
                "subagent runtime stopped before admitting the message",
            )));
            return;
        };
        reg.message_admitted(&self.root_session_id, id, disposition)
            .await;
        let _ = response.send(Ok(disposition));
    }

    async fn delivered(&self, id: MessageId) {
        if let Some(reg) = self.registry.upgrade() {
            reg.message_delivered(&self.root_session_id, id, MessageDisposition::Started)
                .await;
        }
    }

    async fn admit_carried(
        &self,
        id: MessageId,
        response: oneshot::Sender<std::io::Result<MessageDisposition>>,
    ) {
        if self.active.is_some() {
            self.begin_delegation(id).await;
        }
        self.admit(id, response, MessageDisposition::Started).await;
    }

    async fn carry(&mut self, request_id: &str, session_id: &str) {
        let carried = Delivery::carried(request_id, session_id);
        self.carried.extend(carried.iter().copied());
        let mut queued = Vec::new();
        for queue in [&mut self.pending_urgent, &mut self.pending_deferred] {
            queue.retain(|m| {
                if carried.contains(&m.id) {
                    queued.push(m.id);
                    false
                } else {
                    true
                }
            });
        }
        for id in queued {
            self.begin_delegation(id).await;
            self.delivered(id).await;
        }
    }

    async fn begin_delegation(&self, id: MessageId) -> Option<DelegationChange> {
        self.registry
            .upgrade()?
            .begin_message_delivery(&self.root_session_id, id)
            .await
    }

    async fn rollback_delegation(&self, change: Option<DelegationChange>) {
        if let (Some(reg), Some(change)) = (self.registry.upgrade(), change) {
            reg.rollback_message_delivery(&self.root_session_id, change)
                .await;
        }
    }

    fn note_carried(&mut self, delivery: Delivery<'_>) {
        if let Delivery::Messages(messages) = delivery {
            self.carried.extend(messages.iter().map(|m| m.id));
        }
    }

    async fn fail_start(&self, reg: &Registry, error: String) -> std::io::Error {
        reg.harness_turn_start_failed(&self.root_session_id, self.id, error.clone())
            .await;
        std::io::Error::other(error)
    }

    #[inline(never)]
    fn start_turn<'a>(
        &'a mut self,
        prompt: String,
        capacity: TurnCapacity,
        from_peers: bool,
        delivery: Delivery<'a>,
    ) -> RegistryFuture<'a, std::io::Result<Started>> {
        Box::pin(async move {
            let initial = matches!(delivery, Delivery::Task | Delivery::Follow(_));
            if self.active.is_some() {
                return Err(std::io::Error::other(format!(
                    "agent {} is not idle",
                    self.id
                )));
            }
            if self.closing.is_fired() {
                return Err(std::io::Error::other(format!(
                    "agent {} is closing",
                    self.id
                )));
            }
            let registry = self.live_registry()?;
            let session_id = self.live_agent()?.session_id().to_owned();
            let pending = match delivery {
                Delivery::Follow(pending) => Some(pending.clone()),
                _ => {
                    registry
                        .pending_turn(&self.root_session_id, self.id, &session_id)
                        .await?
                }
            };
            let carried = pending
                .as_ref()
                .map(|(id, _)| Delivery::carried(id, &session_id))
                .unwrap_or_default();
            let (prompt, uncarried) = match delivery {
                Delivery::Messages(messages) if !carried.is_empty() => {
                    let rest: Vec<_> = messages
                        .iter()
                        .filter(|m| !carried.contains(&m.id))
                        .map(AgentMessage::prompt)
                        .collect();
                    let count = rest.len();
                    (rest.join("\n\n"), count)
                }
                _ => (prompt, 1),
            };
            let pending_id = pending.as_ref().map(|(id, _)| id.clone());
            let agent = self.live_agent()?;
            let pending = match pending {
                Some((id, input)) => Some((
                    id,
                    agent
                        .decode_durable_prompt(input)
                        .map_err(std::io::Error::other)?,
                )),
                None => None,
            };
            let recovering = pending.is_some();
            let recovery_request_id = pending
                .as_ref()
                .filter(|_| !initial)
                .map(|(id, _)| id.clone());
            if !recovering {
                let (model, thinking, reasoning_mode) =
                    agent.settings().await.map_err(std::io::Error::other)?;
                self.context = Some(AgentContext {
                    model,
                    thinking,
                    reasoning_mode,
                });
            }
            let Some(started) = registry
                .harness_turn_started(
                    &self.root_session_id,
                    self.id,
                    pending
                        .as_ref()
                        .map(|(_, r)| r.instruction_revision().unwrap_or(0)),
                    (!recovering).then_some(self.context.as_ref()).flatten(),
                )
                .await
            else {
                return Err(std::io::Error::other(format!(
                    "agent {} cannot start another turn",
                    self.id
                )));
            };
            let rev = started.revision;
            let (prompt, contract) = match &self.contract {
                Contract::Pending {
                    assignment: Some(assignment),
                } => (
                    format!("{assignment}\n\n{prompt}"),
                    completion_instructions(&self.output_schema),
                ),
                Contract::Pending { assignment: None } => {
                    (prompt, completion_instructions(&self.output_schema))
                }
                Contract::Delivered if from_peers && started.keeps_result => {
                    (prompt, follow_up_reminder())
                }
                Contract::Delivered => (prompt, completion_reminder()),
            };
            let prompt = format!("{prompt}\n\n{contract}");
            let request = match pending {
                Some((id, recovered)) => PromptRequest::new(recovered).request_id(id),
                None => {
                    let p = self
                        .wrap_prompt(Prompt::new(prompt.clone()).with_instruction_revision(rev));
                    let req = PromptRequest::new(p);
                    if crate::sim::mutated(crate::sim::Mutation::DeliveryFresh) {
                        req
                    } else {
                        req.request_id(delivery.request_id(&session_id))
                    }
                }
            };
            if !recovering && let Some(turn) = request.request_id.clone() {
                let value = serde_json::value::to_raw_value(&request.prompt)
                    .map_err(std::io::Error::other)?;
                let ids: Vec<_> = match delivery {
                    Delivery::Messages(messages) => messages.iter().map(|m| m.id).collect(),
                    Delivery::Task | Delivery::Follow(_) => Vec::new(),
                };
                let (of, sends) = registry
                    .facts_of(&self.root_session_id, self.id, ids.clone())
                    .await
                    .unwrap_or_default();
                let input = match (delivery, of) {
                    (Delivery::Messages(_), _) if !sends.is_empty() => {
                        crate::facts::delivered(&sends, &ids, &turn, value)
                    }
                    (Delivery::Task, Some(of)) => crate::facts::started(&of, &turn, value),
                    _ => crate::facts::prompted(&turn, value),
                }
                .map_err(std::io::Error::other)?;
                if let Err(error) = self.log_input(&registry, &session_id, input).await {
                    return Err(self
                        .fail_start(
                            &registry,
                            format!("could not log agent {}'s turn: {error}", self.id),
                        )
                        .await);
                }
            }
            let agent = self.live_agent()?;
            agent.set_parking(registry.hibernates() && !recovering);
            let closing = Arc::clone(&self.closing);
            let prompted = nanocode_sync::select! {
                turn = agent.prompt(request) => Some(turn),
                () = closing.wait() => None,
            };
            let turn = match prompted {
                None => {
                    return Err(self
                        .fail_start(
                            &registry,
                            format!("agent {} closed before its turn started", self.id),
                        )
                        .await);
                }
                Some(Err(error)) => {
                    return Err(self
                        .fail_start(
                            &registry,
                            format!("could not start agent {}: {error}", self.id),
                        )
                        .await);
                }
                Some(Ok(turn)) => turn,
            };
            self.contract = Contract::Delivered;
            let control = turn.control();
            let request = turn.request_id().map(str::to_owned);
            self.activate(request, turn, capacity);
            if let Some(pending_id) = &pending_id {
                self.carry(pending_id, &session_id).await;
            }
            if let Some(request_id) = recovery_request_id {
                if uncarried == 0 {
                    self.note_carried(delivery);
                    return Ok(Started::Prompt);
                }
                let p = self.wrap_prompt(Prompt::new(prompt).with_instruction_revision(rev));
                let encoded = serde_json::to_string(&p).map_err(std::io::Error::other)?;
                let message_id = format!(
                    "subagent-recovery:{request_id}:{}",
                    crate::durable::checkpoint_key(&encoded)
                );
                return match control.steer_with_id(message_id, p).await {
                    Ok(()) => {
                        self.note_carried(delivery);
                        Ok(Started::Prompt)
                    }
                    Err(NanocodeError::TurnNotSteerable | NanocodeError::TurnStopped) => {
                        Ok(Started::RecoveryOnly)
                    }
                    Err(error) => Err(std::io::Error::other(error)),
                };
            }
            self.note_carried(delivery);
            Ok(Started::Prompt)
        })
    }

    async fn log_steer(
        &self,
        registry: &Registry,
        message: &AgentMessage,
        prompt: &Prompt,
    ) -> std::io::Result<()> {
        let (Some(agent), Some(turn)) = (
            self.agent.as_ref(),
            self.active.as_ref().and_then(|a| a.request.clone()),
        ) else {
            return Ok(());
        };
        if registry.facts_host(&self.root_session_id).is_none() {
            return Ok(());
        }
        let (_, sends) = registry
            .facts_of(&self.root_session_id, self.id, vec![message.id])
            .await
            .unwrap_or_default();
        if sends.is_empty() {
            return Ok(());
        }
        let value = serde_json::value::to_raw_value(prompt).map_err(std::io::Error::other)?;
        let input = crate::facts::delivered(&sends, &[message.id], &turn, value)
            .map_err(std::io::Error::other)?;
        self.log_input(registry, agent.session_id(), input).await
    }

    async fn stop_active(&mut self) -> std::io::Result<()> {
        let Some(active) = self.active.as_ref() else {
            return Ok(());
        };
        let closing = Arc::clone(&self.closing);
        let cancellation = nanocode_sync::select! {
            cancellation = active.control.cancel() => cancellation,
            () = closing.wait() => return Ok(()),
        };
        self.finish_active().await;
        match cancellation {
            Ok(()) | Err(NanocodeError::TurnNotCancellable) => Ok(()),
            Err(error) => Err(std::io::Error::other(format!(
                "could not stop agent {}: {error}",
                self.id
            ))),
        }
    }

    async fn finish_active(&mut self) {
        self.submitted = None;
        let Some(mut active) = self.take_active() else {
            return;
        };
        let result =
            nanocode_platform::timeout(crate::runtime::AGENT_STOP_TIMEOUT, &mut active.result)
                .await
                .unwrap_or(Ok(Err(NanocodeError::TurnStopped)));
        self.log_finished(active.request.as_deref(), &result).await;
        self.publish_turn_result(result).await;
    }

    async fn end_submitted_turn(&mut self) {
        self.submitted = None;
        let Some(reg) = self.registry.upgrade() else {
            return;
        };
        if !reg.turn_submitted(&self.root_session_id, self.id).await {
            return;
        }
        nanocode_trace::info!(id = %self.id, "ending a subagent turn whose result is already durable");
        if let Err(error) = self.stop_active().await {
            nanocode_trace::warn!(id = %self.id, %error, "a subagent turn with a durable result did not stop");
        }
        self.start_pending(None).await;
    }

    async fn turn_finished(&mut self, result: Result<AgentResult<TurnResult>, TaskError>) {
        self.submitted = None;
        let active = self.take_active();
        self.log_finished(active.as_ref().and_then(|a| a.request.as_deref()), &result)
            .await;
        if let (Some(active), Ok(Ok(finished))) = (active, &result)
            && self
                .remind(active, finished.usage.clone(), &finished.final_message)
                .await
        {
            return;
        }
        self.publish_turn_result(result).await;
        self.start_pending(None).await;
    }

    async fn remind(
        &mut self,
        active: ActiveTurn,
        usage: Option<TurnUsage>,
        final_message: &str,
    ) -> bool {
        let (Some(reg), Some(agent)) = (self.registry.upgrade(), self.agent.as_ref()) else {
            return false;
        };
        let Some(rev) = reg
            .remind_resumed_turn(&self.root_session_id, self.id, usage, final_message)
            .await
        else {
            return false;
        };
        let prompt =
            self.wrap_prompt(Prompt::new(completion_reminder()).with_instruction_revision(rev));
        let request = format!("subagent-reminder:{}:{rev}", agent.session_id());
        let logged = serde_json::value::to_raw_value(&prompt)
            .map_err(std::io::Error::other)
            .and_then(|v| crate::facts::prompted(&request, v).map_err(std::io::Error::other));
        let logged = match logged {
            Ok(input) => self.log_input(&reg, agent.session_id(), input).await,
            Err(error) => Err(error),
        };
        if let Err(error) = logged {
            nanocode_trace::warn!(id = %self.id, %error, "a resumed subagent turn's reminder was not logged");
            return false;
        }
        match agent
            .prompt(PromptRequest::new(prompt).request_id(request.clone()))
            .await
        {
            Ok(turn) => {
                self.activate(Some(request), turn, active._capacity);
                true
            }
            Err(error) => {
                nanocode_trace::warn!(id = %self.id, %error, "a resumed subagent turn could not be reminded to submit its result");
                false
            }
        }
    }

    async fn log_input(
        &self,
        registry: &Registry,
        session_id: &str,
        input: nanocode_durability_core::Input<Box<serde_json::value::RawValue>>,
    ) -> std::io::Result<()> {
        let Some(host) = registry
            .facts_host(&self.root_session_id)
            .filter(|_| !crate::sim::mutated(crate::sim::Mutation::FactsTurnUnlogged))
        else {
            return Ok(());
        };
        self.log_fact(&host, session_id, crate::facts::stored(input))
            .await
    }

    async fn log_fact(
        &self,
        host: &crate::facts::Host,
        session_id: &str,
        fact: nanocode_durability_core::StoredFact,
    ) -> std::io::Result<()> {
        let log = host.logs.scoped(session_id, false);
        let seq = crate::facts::append(&*log, self.facts_after.load(Ordering::Acquire), fact)
            .await
            .map_err(std::io::Error::other)?;
        self.facts_after.store(seq, Ordering::Release);
        Ok(())
    }

    async fn log_finished(
        &self,
        request: Option<&str>,
        result: &Result<AgentResult<TurnResult>, TaskError>,
    ) {
        let (Some(request), Some(reg), Some(agent)) =
            (request, self.registry.upgrade(), self.agent.as_ref())
        else {
            return;
        };
        let Some(host) = reg.facts_host(&self.root_session_id) else {
            return;
        };
        let outcome = match result {
            Ok(Ok(_)) => nanocode_durability_core::Outcome::Completed,
            Ok(Err(NanocodeError::TurnCancelled)) => nanocode_durability_core::Outcome::Cancelled,
            Ok(Err(_)) | Err(_) => nanocode_durability_core::Outcome::Failed,
        };
        let after = self.facts_after.load(Ordering::Acquire);
        let logged = match crate::facts::finished(request, after, outcome) {
            Ok(fact) => self.log_fact(&host, agent.session_id(), fact).await,
            Err(error) => Err(std::io::Error::other(error)),
        };
        if let Err(error) = logged {
            nanocode_trace::warn!(id = %self.id, %error, "a subagent turn's close was not logged");
        }
    }

    async fn publish_turn_result(&self, result: Result<AgentResult<TurnResult>, TaskError>) {
        let result = result.unwrap_or_else(|error| {
            Err(NanocodeError::InvalidRequest(format!(
                "subagent turn task failed: {error}"
            )))
        });
        if let Some(reg) = self.registry.upgrade() {
            reg.harness_turn_finished(&self.root_session_id, self.id, result)
                .await;
        }
    }

    async fn close(&mut self) -> std::io::Result<()> {
        let shutdown = match self.agent.take() {
            Some(agent) => agent.shutdown().await.map_err(|error| {
                std::io::Error::other(format!("could not close agent {}: {error}", self.id))
            }),
            None => Ok(()),
        };
        self.finish_active().await;
        if let Some(reg) = self.registry.upgrade() {
            reg.harness_closed(&self.root_session_id, self.id).await;
        }
        shutdown
    }
}

fn resumes(message: &AgentMessage) -> bool {
    matches!(message.from, MessageSender::Root)
        && message.body.starts_with(super::durable::RESUME_MESSAGE)
}

fn from_peers(messages: &[AgentMessage]) -> bool {
    messages.iter().all(|m| {
        matches!(m.from, MessageSender::Agent { .. }) && m.purpose != MessagePurpose::Delegate
    })
}
