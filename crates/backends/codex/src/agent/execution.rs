use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};

use nanocode_agent_core::SteerReceiptStatus;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    NanocodeError, Result, ServiceTier,
    client::responses::{ContentItem, MessageRole, ResponseHistory, ResponseItem},
    session::{CommittedSession, SessionSnapshot},
    usage::TurnUsage,
};

#[cfg(not(target_family = "wasm"))]
pub type ExecutionFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[cfg(target_family = "wasm")]
pub type ExecutionFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

pub trait BeforeToolCall: Send + Sync {
    fn before(
        &self,
        call: ToolCallRequest,
    ) -> ExecutionFuture<'_, std::result::Result<ToolCallDecision, String>>;
}

#[derive(Clone, Debug)]
pub struct ToolCallRequest {
    pub session_id: String,
    pub turn_id: String,
    pub call_id: String,
    pub name: String,
    pub input: String,
}

#[derive(Clone, Debug)]
pub enum ToolCallDecision {
    Allow,
    Deny(String),
}

pub trait AfterCompaction: Send + Sync {
    fn additional_context(
        &self,
        request: AfterCompactionRequest,
    ) -> ExecutionFuture<'_, Result<Option<String>>>;
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AfterCompactionRequest {
    pub boundary_id: String,
    pub session_id: String,
    pub root_session_id: String,
}

pub trait BeforeCompaction: Send + Sync {
    fn preserve(
        &self,
        request: BeforeCompactionRequest,
    ) -> ExecutionFuture<'_, Result<CompactionReceipt>>;
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BeforeCompactionRequest {
    pub boundary_id: String,
    pub session_id: String,
    pub root_session_id: String,
    pub messages: Vec<CompactionMessage>,
    pub truncated: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CompactionMessage {
    pub role: MessageRole,
    pub text: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionReceipt {
    pub receipt_id: String,
}

impl CompactionReceipt {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.receipt_id.trim().is_empty() || self.receipt_id.len() > 256 {
            return Err(NanocodeError::BeforeCompactionFailed(
                "host returned an invalid durable receipt".into(),
            ));
        }
        Ok(())
    }
}

impl BeforeCompactionRequest {
    pub(crate) fn from_history(
        boundary_id: String,
        session_id: String,
        root_session_id: String,
        history: &ResponseHistory,
    ) -> Self {
        let mut messages = Vec::new();
        let mut remaining = 32 * 1024;
        let mut truncated = false;
        'history: for item in history.iter_rev() {
            let ResponseItem::Message {
                role: role @ (MessageRole::User | MessageRole::Assistant),
                content,
                ..
            } = item
            else {
                continue;
            };
            if *role == MessageRole::User
                && content.iter().any(|part| {
                    matches!(
                        part,
                        ContentItem::InputText { text }
                            if text.starts_with("<environment_context>")
                                || text.starts_with("# AGENTS.md instructions")
                                || text.starts_with("<turn_aborted>")
                    )
                })
            {
                continue;
            }
            let mut text = String::new();
            for part in content {
                let part = match (role, part) {
                    (MessageRole::User, ContentItem::InputText { text })
                    | (MessageRole::Assistant, ContentItem::OutputText { text, .. })
                    | (MessageRole::Assistant, ContentItem::Refusal { refusal: text })
                        if !text.is_empty() =>
                    {
                        text
                    }
                    _ => continue,
                };
                let bytes = text
                    .len()
                    .saturating_add(part.len())
                    .saturating_add(usize::from(!text.is_empty()));
                if messages.len() == 64 || bytes > remaining {
                    truncated = true;
                    break 'history;
                }
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(part);
            }
            if !text.is_empty() {
                remaining -= text.len();
                messages.push(CompactionMessage { role: *role, text });
            }
        }
        messages.reverse();
        Self {
            boundary_id,
            session_id,
            root_session_id,
            messages,
            truncated,
        }
    }
}

pub enum ExecutionAdmission {
    Execute,
    Resume,
    Completed {
        snapshot: Option<SessionSnapshot>,
        output: ExecutionOutput,
    },
    Failed {
        snapshot: SessionSnapshot,
        error: String,
    },
    Cancelled,
}

pub enum ExecutionStepAdmission {
    Execute,
    Interrupted,
    Replay(String),
}

pub struct ExecutionContinuation {
    pub state_json: String,
    pub history: Vec<ResponseItem>,
    pub prefix: Vec<ResponseItem>,
}

#[derive(Clone, Debug)]
pub struct ExecutionSteer {
    pub index: u32,
    pub accepted_after_model_call_index: u32,
    pub model_call_index: Option<u32>,
    pub input_json: String,
}

pub type IdentifiedExecutionSteer = (Option<String>, ExecutionSteer);

#[derive(Clone, Deserialize, Serialize)]
pub struct ExecutionOutput {
    pub final_message: String,
    pub usage: TurnUsage,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InitialSettings {
    pub model: crate::Model,
    pub thinking: crate::Thinking,
    pub service_tier: ServiceTier,
}

fn unsupported<'a, T: 'a>(capability: &'static str) -> ExecutionFuture<'a, Result<T>> {
    Box::pin(async move { Err(NanocodeError::ExecutionPolicyCapabilityUnsupported { capability }) })
}

pub trait ExecutionPolicy: Send + Sync {
    fn durable_state_id(&self) -> Option<String> {
        None
    }
    #[doc(hidden)]
    fn facts(&self) -> Option<&crate::durability::CodexFacts> {
        None
    }
    #[doc(hidden)]
    fn facts_store(&self) -> Option<nanocode_durability::SharedStore> {
        None
    }
    fn commits_initial(&self) -> bool {
        false
    }
    #[doc(hidden)]
    fn logical_turn(&self) -> Option<(u64, Option<String>)> {
        None
    }
    fn branch(&self, _child: &crate::SessionInfo) -> Result<Option<Arc<dyn ExecutionPolicy>>> {
        Ok(None)
    }
    fn recover_failure<'a>(
        &'a self,
        _operation_id: String,
        error: NanocodeError,
    ) -> ExecutionFuture<'a, NanocodeError> {
        Box::pin(async move { error })
    }
    fn shutdown<'a>(&'a self) -> ExecutionFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn commit_checkpoint<'a>(
        &'a self,
        _snapshot: SessionSnapshot,
    ) -> ExecutionFuture<'a, Result<()>> {
        unsupported("commit_checkpoint")
    }
    fn commit_initial_checkpoint<'a>(
        &'a self,
        _snapshot: Option<SessionSnapshot>,
        _settings: InitialSettings,
    ) -> ExecutionFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn discard_initial_checkpoint<'a>(&'a self) -> ExecutionFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn admit<'a>(
        &'a self,
        operation_id: String,
        input_json: String,
    ) -> ExecutionFuture<'a, Result<ExecutionAdmission>>;
    fn admit_automatic<'a>(
        &'a self,
        candidate_operation_id: String,
        input_json: String,
    ) -> ExecutionFuture<'a, Result<(String, ExecutionAdmission)>>;
    fn release<'a>(&'a self, operation_id: String) -> ExecutionFuture<'a, ()>;
    fn cancel<'a>(
        &'a self,
        _operation_id: String,
        _snapshot: Option<SessionSnapshot>,
    ) -> ExecutionFuture<'a, Result<()>> {
        unsupported("cancel")
    }
    fn begin_attempt<'a>(&'a self, operation_id: String) -> ExecutionFuture<'a, Result<()>>;
    fn accept_steer<'a>(
        &'a self,
        _operation_id: String,
        _accepted_after_model_call_index: u32,
        _input_json: String,
    ) -> ExecutionFuture<'a, Result<u32>> {
        unsupported("accept_steer")
    }
    fn supports_steer_receipts(&self) -> bool {
        false
    }
    fn identified_steer_accepted<'a>(
        &'a self,
        _message_id: String,
        _input_json: String,
    ) -> ExecutionFuture<'a, Result<bool>> {
        Box::pin(async { Ok(false) })
    }
    fn unfinished_operation<'a>(&'a self, _id: String) -> ExecutionFuture<'a, Result<bool>> {
        Box::pin(async { Ok(false) })
    }
    fn steer_receipt<'a>(
        &'a self,
        _message_id: String,
        _input_json: String,
    ) -> ExecutionFuture<'a, Result<SteerReceiptStatus>> {
        Box::pin(async { Ok(SteerReceiptStatus::Unknown) })
    }
    fn accept_identified_steer<'a>(
        &'a self,
        operation_id: String,
        _message_id: String,
        accepted_after_model_call_index: u32,
        input_json: String,
    ) -> ExecutionFuture<'a, Result<Option<u32>>> {
        Box::pin(async move {
            self.accept_steer(operation_id, accepted_after_model_call_index, input_json)
                .await
                .map(Some)
        })
    }
    #[allow(clippy::type_complexity)]
    fn carry_steers<'a>(
        &'a self,
        _operation_id: String,
        _steers: Vec<(String, String)>,
    ) -> ExecutionFuture<'a, Result<Vec<Option<(u32, u32)>>>> {
        unsupported("carry_steers")
    }
    fn retained_steers<'a>(
        &'a self,
        _operation_id: String,
    ) -> ExecutionFuture<'a, Result<Vec<ExecutionSteer>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn retained_identified_steers<'a>(
        &'a self,
        operation_id: String,
    ) -> ExecutionFuture<'a, Result<Vec<IdentifiedExecutionSteer>>> {
        Box::pin(async move {
            self.retained_steers(operation_id)
                .await
                .map(|steers| steers.into_iter().map(|steer| (None, steer)).collect())
        })
    }
    fn withdraw_steer<'a>(
        &'a self,
        _operation_id: String,
        _steer_index: u32,
    ) -> ExecutionFuture<'a, Result<()>> {
        unsupported("withdraw_steer")
    }
    fn bind_steer<'a>(
        &'a self,
        _operation_id: String,
        _steer_index: u32,
        _model_call_index: u32,
    ) -> ExecutionFuture<'a, Result<()>> {
        unsupported("bind_steer")
    }
    fn continuation<'a>(
        &'a self,
        operation_id: String,
    ) -> ExecutionFuture<'a, Result<Option<ExecutionContinuation>>>;
    fn advance<'a>(
        &'a self,
        operation_id: String,
        continuation: ExecutionContinuation,
    ) -> ExecutionFuture<'a, Result<()>>;
    #[doc(hidden)]
    fn advance_history<'a>(
        &'a self,
        operation_id: String,
        state_json: String,
        history: ResponseHistory,
        prefix: Arc<[ResponseItem]>,
        next_step: Option<(String, String, String)>,
    ) -> ExecutionFuture<'a, Result<Option<ExecutionStepAdmission>>> {
        Box::pin(async move {
            self.advance(
                operation_id.clone(),
                ExecutionContinuation {
                    state_json,
                    history: history.iter().cloned().collect(),
                    prefix: prefix.to_vec(),
                },
            )
            .await?;
            match next_step {
                Some((step_id, kind, input_json)) => self
                    .begin_step(operation_id, step_id, kind, input_json)
                    .await
                    .map(Some),
                None => Ok(None),
            }
        })
    }
    fn begin_step<'a>(
        &'a self,
        operation_id: String,
        step_id: String,
        kind: String,
        input_json: String,
    ) -> ExecutionFuture<'a, Result<ExecutionStepAdmission>>;
    fn complete_step<'a>(
        &'a self,
        operation_id: String,
        step_id: String,
        output_json: String,
    ) -> ExecutionFuture<'a, Result<()>>;
    fn complete_model_step<'a>(
        &'a self,
        operation_id: String,
        step_id: String,
        output_json: String,
    ) -> ExecutionFuture<'a, Result<()>> {
        self.complete_step(operation_id, step_id, output_json)
    }
    #[doc(hidden)]
    fn complete_step_deferred<'a>(
        &'a self,
        operation_id: String,
        step_id: String,
        output_json: String,
    ) -> ExecutionFuture<'a, Result<()>> {
        self.complete_step(operation_id, step_id, output_json)
    }
    #[doc(hidden)]
    fn advance_history_deferred<'a>(
        &'a self,
        operation_id: String,
        state_json: String,
        history: ResponseHistory,
        prefix: Arc<[ResponseItem]>,
    ) -> ExecutionFuture<'a, Result<()>> {
        Box::pin(async move {
            self.advance_history(operation_id, state_json, history, prefix, None)
                .await
                .map(drop)
        })
    }
    fn complete<'a>(
        &'a self,
        operation_id: String,
        snapshot: SessionSnapshot,
        output: ExecutionOutput,
    ) -> ExecutionFuture<'a, Result<()>>;
    fn fail_attempt<'a>(
        &'a self,
        operation_id: String,
        error: String,
    ) -> ExecutionFuture<'a, Result<()>>;
    fn fail<'a>(
        &'a self,
        operation_id: String,
        snapshot: SessionSnapshot,
        error: String,
    ) -> ExecutionFuture<'a, Result<()>>;
}

#[derive(Clone, Default)]
pub(super) struct ExecutionConfig {
    policy: Option<ExecutionPolicyRecipe>,
}

#[derive(Clone)]
enum ExecutionPolicyRecipe {
    Shared(Arc<dyn ExecutionPolicy>),
    PerAgent(Arc<dyn Fn() -> Result<Arc<dyn ExecutionPolicy>> + Send + Sync>),
}

impl ExecutionConfig {
    pub(super) fn set_policy(&mut self, policy: Arc<dyn ExecutionPolicy>) {
        self.policy = Some(ExecutionPolicyRecipe::Shared(policy));
    }

    pub(super) fn set_policy_factory(
        &mut self,
        factory: Arc<dyn Fn() -> Result<Arc<dyn ExecutionPolicy>> + Send + Sync>,
    ) {
        self.policy = Some(ExecutionPolicyRecipe::PerAgent(factory));
    }

    pub(super) const fn for_facts_child(&self) -> Self {
        Self { policy: None }
    }

    pub(super) fn for_new_thread(
        &self,
        operation: &'static str,
        branch_policy: Option<Arc<dyn ExecutionPolicy>>,
        journal_backed: bool,
    ) -> Result<Self> {
        if self.policy.is_some()
            && branch_policy.is_none()
            && !(journal_backed && operation != "fork")
        {
            return Err(NanocodeError::ExecutionPolicyBranchUnsupported { operation });
        }
        Ok(Self {
            policy: branch_policy.map(ExecutionPolicyRecipe::Shared),
        })
    }

    pub(super) fn start(&self) -> Result<Execution> {
        let policy = match &self.policy {
            Some(ExecutionPolicyRecipe::Shared(policy)) => Some(Arc::clone(policy)),
            Some(ExecutionPolicyRecipe::PerAgent(factory)) => Some(factory()?),
            None => None,
        };
        Ok(Execution { policy })
    }
}

#[derive(Clone)]
pub(super) struct Execution {
    policy: Option<Arc<dyn ExecutionPolicy>>,
}

#[derive(Serialize)]
struct StandaloneCompactionInput<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<&'a str>,
    kind: &'static str,
    base_checkpoint: Option<StandaloneCompactionBase>,
    model: &'static str,
    effort: &'static str,
    #[serde(
        flatten,
        serialize_with = "crate::service_tier_serde::serialize_admission"
    )]
    service_tier: ServiceTier,
    workspace: Option<String>,
}

#[derive(Serialize)]
struct StandaloneCompactionBase {
    lineage_id: String,
    prompt_cache_key: String,
    workspace: String,
    history: Vec<ResponseItem>,
}

impl Execution {
    pub(super) fn policy(&self) -> Option<&Arc<dyn ExecutionPolicy>> {
        self.policy.as_ref()
    }

    pub(super) fn accepted_input(
        events: &crate::client::__private::EventSink,
        prompt: &crate::client::Prompt,
        kind: &str,
        request_id: Option<&str>,
    ) -> Result<()> {
        let turn_id = events.turn_id().unwrap_or(events.request_id()).to_owned();
        let item_id = if kind == "prompt" {
            format!("{turn_id}:prompt")
        } else {
            format!(
                "{turn_id}:steer:{}",
                request_id
                    .map(str::to_owned)
                    .unwrap_or_else(|| nanocode_platform::uuid_v7().to_string())
            )
        };
        let input = crate::client::events::AcceptedInput {
            session_id: events.request_id().to_owned(),
            turn_id,
            item_id,
            kind: kind.to_owned(),
            request_id: request_id.map(str::to_owned),
            input: prompt.instruction.clone(),
        };
        events.emit(crate::client::events::AgentEventKind::InputAccepted, &input)?;
        Ok(())
    }

    pub(super) async fn recover_failure<T>(
        &self,
        operation_id: Option<&str>,
        outcome: Result<T>,
    ) -> Result<T> {
        match (&self.policy, operation_id, outcome) {
            (Some(policy), Some(id), Err(error)) => {
                Err(policy.recover_failure(id.to_owned(), error).await)
            }
            (_, _, outcome) => outcome,
        }
    }

    pub(super) fn branch_policy(
        &self,
        child: &crate::SessionInfo,
    ) -> Result<Option<Arc<dyn ExecutionPolicy>>> {
        self.policy.as_ref().map_or(Ok(None), |p| p.branch(child))
    }

    pub(super) async fn admit<T: Serialize + ?Sized>(
        &self,
        operation_id: &str,
        input: &T,
    ) -> Result<ExecutionAdmission> {
        let Some(policy) = &self.policy else {
            return if crate::sim::mutated(crate::sim::Mutation::IdentifiedRefused) {
                Err(NanocodeError::ExecutionPolicyNotConfigured)
            } else {
                Ok(ExecutionAdmission::Execute)
            };
        };
        policy.admit(operation_id.to_owned(), encode(input)?).await
    }

    pub(super) async fn steer_receipt<T: Serialize + ?Sized>(
        &self,
        message_id: String,
        input: &T,
    ) -> Result<SteerReceiptStatus> {
        match &self.policy {
            Some(policy) => policy.steer_receipt(message_id, encode(input)?).await,
            None => Ok(SteerReceiptStatus::Unknown),
        }
    }

    pub(super) async fn identified_steer_accepted<T: Serialize + ?Sized>(
        &self,
        message_id: String,
        input: &T,
    ) -> Result<bool> {
        match &self.policy {
            Some(policy) => {
                policy
                    .identified_steer_accepted(message_id, encode(input)?)
                    .await
            }
            None => Ok(false),
        }
    }

    pub(super) async fn unfinished_operation(&self, id: String) -> Result<bool> {
        match &self.policy {
            Some(policy) => policy.unfinished_operation(id).await,
            None => Ok(false),
        }
    }

    pub(super) async fn admit_automatic<T: Serialize + ?Sized>(
        &self,
        candidate_operation_id: String,
        input: &T,
    ) -> Result<(String, ExecutionAdmission)> {
        let Some(policy) = &self.policy else {
            return Ok((candidate_operation_id, ExecutionAdmission::Execute));
        };
        policy
            .admit_automatic(candidate_operation_id, encode(input)?)
            .await
    }

    pub(super) async fn release_claim(&self, operation_id: &str) {
        if let Some(policy) = &self.policy {
            policy.release(operation_id.to_owned()).await;
        }
    }

    pub(super) async fn cancel_operation<T: Serialize + ?Sized>(
        &self,
        operation_id: &str,
        input: &T,
    ) -> Result<()> {
        let Some(policy) = &self.policy else {
            return Ok(());
        };
        cancel_with_reclaim(policy, operation_id.to_owned(), Some(encode(input)?), None).await
    }

    pub(super) fn start_turn(
        &self,
        prompt: &crate::client::Prompt,
        operation_id: Option<String>,
    ) -> ExecutionTurn {
        ExecutionTurn {
            policy: self.policy.clone(),
            operation_id,
            operation_input: Some(ExecutionInput::Prompt(prompt.clone())),
            outcome: ExecutionOutcome::Started,
        }
    }

    pub(super) async fn admit_compaction(
        &self,
        base_checkpoint: Option<&CommittedSession>,
        model: crate::client::Model,
        effort: crate::client::Thinking,
        service_tier: ServiceTier,
        workspace: Option<&str>,
        instructions: Option<&str>,
    ) -> Result<(Option<String>, Option<String>, ExecutionAdmission)> {
        let Some(policy) = &self.policy else {
            return Ok((None, None, ExecutionAdmission::Execute));
        };
        if let Some(facts) = policy.facts().filter(|facts| facts.keeps_only_facts())
            && !crate::sim::mutated(crate::sim::Mutation::CompactionWithoutTemplate)
            && facts
                .read(|fold| fold.rendered_template().is_none())
                .await?
        {
            return Err(NanocodeError::InvalidRequest(
                "run a turn before compacting a session without a rendering template".to_owned(),
            ));
        }
        let base_checkpoint = base_checkpoint.map(|checkpoint| {
            let mut history = checkpoint.model().snapshot_history();
            for item in &mut history {
                item.strip_unbound_id();
            }
            StandaloneCompactionBase {
                lineage_id: checkpoint.lineage_id().to_owned(),
                prompt_cache_key: checkpoint.model().prompt_cache_key().to_owned(),
                workspace: checkpoint.model().workspace().to_owned(),
                history,
            }
        });
        let input_json = encode(&StandaloneCompactionInput {
            instructions,
            kind: "standalone_compaction",
            base_checkpoint,
            model: model.as_str(),
            effort: effort.as_str(),
            service_tier,
            workspace: workspace.map(str::to_owned),
        })?;
        let candidate = format!(
            "standalone-compaction-{}",
            crate::session::SessionId::default()
        );
        let (operation_id, admission) = policy
            .admit_automatic(candidate, input_json.clone())
            .await?;
        Ok((Some(operation_id), Some(input_json), admission))
    }

    pub(super) fn start_compaction(
        &self,
        operation_id: Option<String>,
        operation_input: Option<String>,
    ) -> ExecutionTurn {
        ExecutionTurn {
            policy: self.policy.clone(),
            operation_id,
            operation_input: operation_input.map(ExecutionInput::Encoded),
            outcome: ExecutionOutcome::Started,
        }
    }

    pub(super) async fn persist(
        &self,
        checkpoint: &CommittedSession,
        turn: ExecutionTurn,
    ) -> Result<()> {
        let Some(policy) = turn.policy else {
            return Ok(());
        };
        let Some(operation_id) = turn.operation_id else {
            return policy.commit_checkpoint(checkpoint.snapshot()).await;
        };
        match turn.outcome {
            ExecutionOutcome::Completed(output) => {
                policy
                    .complete(operation_id, checkpoint.snapshot(), output)
                    .await
            }
            ExecutionOutcome::Interrupted => {
                let input = turn
                    .operation_input
                    .as_ref()
                    .map(ExecutionInput::encode)
                    .transpose()?;
                cancel_with_reclaim(&policy, operation_id, input, Some(checkpoint.snapshot())).await
            }
            ExecutionOutcome::Failed { error, retryable } => {
                if retryable {
                    policy.fail_attempt(operation_id, error).await
                } else {
                    policy
                        .fail(operation_id, checkpoint.snapshot(), error)
                        .await
                }
            }
            ExecutionOutcome::Started => Err(NanocodeError::InvalidExecutionPolicy(
                "an operation reached persistence without a terminal attempt outcome".to_owned(),
            )),
        }
    }

    pub(super) async fn shutdown(&self) -> Result<()> {
        match &self.policy {
            Some(policy) => policy.shutdown().await,
            None => Ok(()),
        }
    }
}

#[derive(Clone)]
pub(crate) struct ExecutionSteps {
    policy: Arc<dyn ExecutionPolicy>,
    operation_id: String,
}

#[derive(Clone)]
pub(crate) struct QueuedSteer {
    pub(crate) message_id: Option<String>,
    pub(crate) delivery: Arc<Delivery>,
    pub(crate) durable_index: Option<u32>,
    pub(crate) accepted_after_model_call_index: u32,
    pub(crate) model_call_index: Option<u32>,
    pub(crate) prompt: crate::client::Prompt,
}

pub(super) struct SteerReceipt {
    pub(super) durable_index: Option<u32>,
    pub(super) delivery: Arc<Delivery>,
}

pub(crate) type SteerQueue = Arc<nanocode_sync::Inbox<QueuedSteer>>;
pub(super) type SteerSender = std::sync::Weak<nanocode_sync::Inbox<QueuedSteer>>;

const DELIVERY_PENDING: u8 = 0;
const DELIVERY_CONSUMED: u8 = 1;
const DELIVERY_WITHDRAWN: u8 = 2;
const DELIVERY_WITHDRAWING: u8 = 3;

pub(crate) struct Delivery {
    state: AtomicU8,
    settled: nanocode_sync::Swap<nanocode_sync::Signal>,
}

impl Delivery {
    pub(crate) fn pending() -> Arc<Self> {
        Arc::new(Self {
            state: AtomicU8::new(DELIVERY_PENDING),
            settled: nanocode_sync::Swap::default(),
        })
    }

    pub(crate) fn get(&self) -> SteerDelivery {
        match self.state.load(Ordering::Acquire) {
            DELIVERY_CONSUMED => SteerDelivery::Consumed,
            DELIVERY_WITHDRAWN => SteerDelivery::Withdrawn,
            _ => SteerDelivery::Pending,
        }
    }

    fn begin_withdraw(&self) -> bool {
        self.settled.store(Arc::default());
        self.state
            .compare_exchange(
                DELIVERY_PENDING,
                DELIVERY_WITHDRAWING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    fn finish_withdraw(&self, withdrawn: bool) {
        self.state.store(
            if withdrawn {
                DELIVERY_WITHDRAWN
            } else {
                DELIVERY_PENDING
            },
            Ordering::Release,
        );
        self.settled.load().fire();
    }

    pub(crate) async fn consume(&self) -> bool {
        loop {
            match self.state.compare_exchange(
                DELIVERY_PENDING,
                DELIVERY_CONSUMED,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(DELIVERY_WITHDRAWING) => {
                    let settled = self.settled.load_full();
                    if self.state.load(Ordering::Acquire) == DELIVERY_WITHDRAWING {
                        settled.wait().await;
                    }
                }
                Err(_) => return false,
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SteerDelivery {
    Pending,
    Consumed,
    Withdrawn,
}

pub(crate) enum ExecutionStep<O> {
    Execute,
    Interrupted,
    Replay(O),
}

impl ExecutionSteps {
    pub(crate) fn operation_id(&self) -> &str {
        &self.operation_id
    }

    pub(crate) fn facts(&self) -> Option<&crate::durability::CodexFacts> {
        self.policy.facts()
    }

    pub(crate) async fn resumes_from_facts(&self) -> Result<bool> {
        Ok(self
            .policy
            .continuation(self.operation_id.clone())
            .await?
            .is_some())
    }

    pub(crate) async fn continuation<T: DeserializeOwned>(
        &self,
    ) -> Result<Option<(T, Vec<ResponseItem>, Vec<ResponseItem>)>> {
        self.policy
            .continuation(self.operation_id.clone())
            .await?
            .map(|saved| Ok((decode(&saved.state_json)?, saved.history, saved.prefix)))
            .transpose()
    }

    pub(crate) async fn advance<T, I, O>(
        &self,
        state: &T,
        history: ResponseHistory,
        prefix: Arc<[ResponseItem]>,
        next_step: Option<(String, &str, &I)>,
    ) -> Result<Option<ExecutionStep<O>>>
    where
        T: Serialize,
        I: Serialize + ?Sized,
        O: DeserializeOwned,
    {
        let next_step = next_step
            .map(|(step_id, kind, input)| {
                Ok::<_, NanocodeError>((step_id, kind.to_owned(), encode(input)?))
            })
            .transpose()?;
        self.policy
            .advance_history(
                self.operation_id.clone(),
                encode(state)?,
                history,
                prefix,
                next_step,
            )
            .await?
            .map(admitted_step)
            .transpose()
    }

    pub(crate) async fn bind_steer(&self, steer_index: u32, model_call_index: u32) -> Result<()> {
        self.policy
            .bind_steer(self.operation_id.clone(), steer_index, model_call_index)
            .await
    }

    pub(crate) async fn begin<I, O>(
        &self,
        step_id: impl Into<String>,
        kind: impl Into<String>,
        input: &I,
    ) -> Result<ExecutionStep<O>>
    where
        I: Serialize + ?Sized,
        O: DeserializeOwned,
    {
        admitted_step(
            self.policy
                .begin_step(
                    self.operation_id.clone(),
                    step_id.into(),
                    kind.into(),
                    encode(input)?,
                )
                .await?,
        )
    }

    pub(crate) async fn complete<O: Serialize + ?Sized>(
        &self,
        step_id: impl Into<String>,
        output: &O,
    ) -> Result<()> {
        self.policy
            .complete_step(self.operation_id.clone(), step_id.into(), encode(output)?)
            .await
    }

    pub(crate) async fn complete_deferred<O: Serialize + ?Sized>(
        &self,
        step_id: impl Into<String>,
        output: &O,
    ) -> Result<()> {
        self.policy
            .complete_step_deferred(self.operation_id.clone(), step_id.into(), encode(output)?)
            .await
    }

    pub(crate) async fn advance_deferred<T: Serialize>(
        &self,
        state: &T,
        history: ResponseHistory,
        prefix: Arc<[ResponseItem]>,
    ) -> Result<()> {
        self.policy
            .advance_history_deferred(self.operation_id.clone(), encode(state)?, history, prefix)
            .await
    }

    pub(crate) async fn complete_model<O: Serialize + ?Sized>(
        &self,
        step_id: impl Into<String>,
        output: &O,
    ) -> Result<()> {
        self.policy
            .complete_model_step(self.operation_id.clone(), step_id.into(), encode(output)?)
            .await
    }
}

fn admitted_step<O: DeserializeOwned>(
    admission: ExecutionStepAdmission,
) -> Result<ExecutionStep<O>> {
    match admission {
        ExecutionStepAdmission::Execute => Ok(ExecutionStep::Execute),
        ExecutionStepAdmission::Interrupted => Ok(ExecutionStep::Interrupted),
        ExecutionStepAdmission::Replay(output) => Ok(ExecutionStep::Replay(decode(&output)?)),
    }
}

enum ExecutionOutcome {
    Started,
    Completed(ExecutionOutput),
    Interrupted,
    Failed { error: String, retryable: bool },
}

enum ExecutionInput {
    Prompt(crate::client::Prompt),
    Encoded(String),
}

impl ExecutionInput {
    fn encode(&self) -> Result<String> {
        match self {
            Self::Prompt(prompt) => encode(prompt),
            Self::Encoded(input) => Ok(input.clone()),
        }
    }
}

pub(super) struct ExecutionTurn {
    policy: Option<Arc<dyn ExecutionPolicy>>,
    operation_id: Option<String>,
    operation_input: Option<ExecutionInput>,
    outcome: ExecutionOutcome,
}

impl ExecutionTurn {
    pub(super) async fn begin(
        &self,
        carried: &[(String, crate::client::Prompt)],
    ) -> Result<(Vec<QueuedSteer>, Vec<String>)> {
        let mut accepted = Vec::new();
        let (Some(policy), Some(operation_id)) = (&self.policy, &self.operation_id) else {
            if !carried.is_empty() {
                return Err(NanocodeError::ExecutionPolicyCapabilityUnsupported {
                    capability: "carry_steers",
                });
            }
            return Ok((Vec::new(), accepted));
        };
        policy.begin_attempt(operation_id.clone()).await?;
        if !carried.is_empty() {
            let steers = carried
                .iter()
                .map(|(id, prompt)| Ok((id.clone(), encode(prompt)?)))
                .collect::<Result<Vec<_>>>()?;
            let carried_now = policy.carry_steers(operation_id.clone(), steers).await?;
            assert_eq!(
                carried_now.len(),
                carried.len(),
                "the store answers every carried steer"
            );
            accepted.extend(
                carried
                    .iter()
                    .zip(carried_now)
                    .filter_map(|((id, _), now)| now.map(|_| id.clone())),
            );
        }
        let retained = policy
            .retained_identified_steers(operation_id.clone())
            .await?
            .into_iter()
            .map(|(message_id, steer)| {
                Ok(QueuedSteer {
                    message_id,
                    delivery: Delivery::pending(),
                    durable_index: Some(steer.index),
                    accepted_after_model_call_index: steer.accepted_after_model_call_index,
                    model_call_index: steer.model_call_index,
                    prompt: decode(&steer.input_json)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok((retained, accepted))
    }

    pub(super) fn steps(&self) -> Option<ExecutionSteps> {
        Some(ExecutionSteps {
            policy: self.policy.clone()?,
            operation_id: self.operation_id.clone()?,
        })
    }

    pub(super) async fn withdraw_steer(&self, steer: &SteerReceipt) -> Result<bool> {
        if !steer.delivery.begin_withdraw() {
            return Ok(false);
        }
        let withdrawn = match (&self.policy, &self.operation_id, steer.durable_index) {
            (Some(policy), Some(operation_id), Some(index)) => {
                policy.withdraw_steer(operation_id.clone(), index).await
            }
            _ => Ok(()),
        };
        steer.delivery.finish_withdraw(withdrawn.is_ok());
        withdrawn.map(|()| true)
    }

    pub(super) async fn accept_steer(
        &self,
        prompt: crate::client::Prompt,
        message_id: Option<String>,
        accepted_after_model_call_index: u32,
    ) -> Result<Option<QueuedSteer>> {
        let durable_index = match (&self.policy, &self.operation_id, &message_id) {
            (Some(policy), Some(operation_id), Some(id)) => {
                let Some(index) = policy
                    .accept_identified_steer(
                        operation_id.clone(),
                        id.clone(),
                        accepted_after_model_call_index,
                        encode(&prompt)?,
                    )
                    .await?
                else {
                    return Ok(None);
                };
                Some(index)
            }
            (Some(policy), Some(operation_id), None) => Some(
                policy
                    .accept_steer(
                        operation_id.clone(),
                        accepted_after_model_call_index,
                        encode(&prompt)?,
                    )
                    .await?,
            ),
            _ => None,
        };
        Ok(Some(QueuedSteer {
            message_id,
            delivery: Delivery::pending(),
            durable_index,
            accepted_after_model_call_index,
            model_call_index: None,
            prompt,
        }))
    }

    pub(super) fn completed(mut self, final_message: String, usage: TurnUsage) -> Self {
        self.outcome = ExecutionOutcome::Completed(ExecutionOutput {
            final_message,
            usage,
        });
        self
    }

    pub(super) fn interrupted(mut self) -> Self {
        self.outcome = ExecutionOutcome::Interrupted;
        self
    }

    pub(super) fn failed(mut self, error: impl Into<String>, retryable: bool) -> Self {
        self.outcome = ExecutionOutcome::Failed {
            error: error.into(),
            retryable,
        };
        self
    }

    pub(super) async fn fail_without_checkpoint(self) -> Result<()> {
        let (Some(policy), Some(operation_id)) = (self.policy, self.operation_id) else {
            return Ok(());
        };
        policy
            .fail_attempt(
                operation_id,
                "agent turn failed before checkpointing".to_owned(),
            )
            .await
    }
}

async fn cancel_with_reclaim(
    policy: &Arc<dyn ExecutionPolicy>,
    operation_id: String,
    input_json: Option<String>,
    snapshot: Option<SessionSnapshot>,
) -> Result<()> {
    let outcome = policy.cancel(operation_id.clone(), snapshot.clone()).await;
    if !outcome.as_ref().is_err_and(|error| {
        matches!(
            error.execution_policy_disposition(),
            Some(crate::ExecutionPolicyDisposition::Retry)
        )
    }) {
        return outcome;
    }
    let input_json = input_json.ok_or_else(|| {
        NanocodeError::InvalidExecutionPolicy(format!(
            "cancel retry for operation `{operation_id}` did not retain its admission input"
        ))
    })?;
    match policy
        .admit(operation_id.clone(), input_json)
        .await
        .map_err(reopen_after_cancel_retry)?
    {
        ExecutionAdmission::Execute | ExecutionAdmission::Resume => {
            if snapshot.is_some() {
                policy
                    .begin_attempt(operation_id.clone())
                    .await
                    .map_err(reopen_after_cancel_retry)?;
            }
            policy
                .cancel(operation_id, snapshot)
                .await
                .map_err(reopen_after_cancel_retry)
        }
        ExecutionAdmission::Cancelled => Ok(()),
        ExecutionAdmission::Completed { .. } | ExecutionAdmission::Failed { .. } => {
            Err(NanocodeError::InvalidExecutionPolicy(format!(
                "cancel retry for operation `{operation_id}` replayed an incompatible terminal outcome"
            )))
        }
    }
}

fn reopen_after_cancel_retry(error: NanocodeError) -> NanocodeError {
    if matches!(
        error.execution_policy_disposition(),
        Some(crate::ExecutionPolicyDisposition::Retry)
    ) {
        NanocodeError::execution_policy_with_disposition(
            "cancellation recovery",
            crate::ExecutionPolicyDisposition::Reopen,
            error,
        )
    } else {
        error
    }
}

fn encode<T: Serialize + ?Sized>(value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(NanocodeError::ExecutionPayload)
}

fn decode<T: DeserializeOwned>(value: &str) -> Result<T> {
    serde_json::from_str(value).map_err(NanocodeError::ExecutionPayload)
}
