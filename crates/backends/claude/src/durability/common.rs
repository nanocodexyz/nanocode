use std::sync::{Arc, LazyLock};

use nanocode_agent_core::{
    Agent, AgentEvents, BackendRequest, NanocodeError, Result as AgentResult, SteerReceiptStatus,
    backend::BackendFuture,
};
use nanocode_durability_core::{ContentRef, Digest, EncodedPayload, FactLog};
use nanocode_http::types::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};

use super::{ClaudeCheckpointFormat, ClaudeFacts, fold::SteerReceipt};
use crate::{
    ANTHROPIC_VERSION, Claude, ClaudeBuilder, ContentBlock, MessageResponse, PreparedWire, Role,
    StopReason, Usage,
    durability_rt::{
        CheckpointFormat, DurableAgentExt as _, DurableBackendRegistration, DurableSession, Error,
        agent_error,
        facts::{COMPLETION_REQUEST_PREFIX, Fact, Input, InputKind, MOVED, PENDING_AFTER},
    },
    execution::{BeginRequest, JournalWrite, Step},
    messages_headers,
};

#[derive(Debug, PartialEq, Deserialize)]
pub(crate) struct Prefix {
    #[serde(default)]
    pub(crate) system: Option<Arc<Value>>,
    #[serde(default)]
    pub(crate) tools: Vec<crate::ClaudeToolSpec>,
}

static PREFIXES: LazyLock<nanocode_sync::AtomMap<String, Arc<Prefix>>> =
    LazyLock::new(nanocode_sync::AtomMap::default);

pub(crate) fn prefix(key: &str) -> Option<Arc<Prefix>> {
    PREFIXES.get(key)
}

pub fn forget_templates() {
    PREFIXES.update(|prefixes| *prefixes = nanocode_sync::Map::default());
}

#[cfg(not(nanocode_gates_only))]
pub(crate) fn keep_prefix(key: &str, prefix: &Arc<Prefix>) {
    if PREFIXES.get(key).is_none() {
        PREFIXES.insert(key.to_owned(), Arc::clone(prefix));
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Referenced {
    pub(crate) id: String,
    pub(crate) role: Role,
    pub(crate) model: String,
    #[serde(default)]
    pub(crate) stop_reason: Option<StopReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) stop_details: Option<Value>,
    pub(crate) usage: Usage,
    #[serde(default)]
    pub(crate) container: Option<Value>,
    pub(crate) calls: Vec<ReferencedCall>,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct ReferencedCall {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) block: u32,
}

impl Referenced {
    pub(crate) fn of(response: &MessageResponse) -> Self {
        let calls = (0_u32..)
            .zip(&response.content)
            .filter_map(|(block, content)| match content {
                ContentBlock::ToolUse { id, name, .. } => Some(ReferencedCall {
                    id: id.clone(),
                    name: name.clone(),
                    block,
                }),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            calls.len() <= response.content.len(),
            "a response names at most one call per block"
        );
        Self {
            id: response.id.clone(),
            role: response.role,
            model: response.model.clone(),
            stop_reason: response.stop_reason,
            stop_details: response.stop_details.clone(),
            usage: response.usage.clone(),
            container: response.container.clone(),
            calls,
        }
    }
}

pub(crate) fn content_ref(record: &EncodedPayload) -> nanocode_durability_core::Result<ContentRef> {
    let json = record.json()?;
    assert!(!record.key().is_empty(), "an owner record has a key");
    Ok(ContentRef::Record {
        key: record.key().to_owned(),
        bytes: json.len() as u64,
        digest: Digest::of(json.as_bytes()),
    })
}

impl DurableBackendRegistration for ClaudeBuilder {
    fn checkpoint_format(&self) -> Option<Arc<dyn CheckpointFormat>> {
        Some(Arc::new(ClaudeCheckpointFormat))
    }

    fn build_durable(
        &self,
        request: BackendRequest,
        state: DurableSession,
    ) -> BackendFuture<AgentResult<(Agent, AgentEvents)>> {
        let prepared = self.clone().prepare(request);
        Box::pin(async move { prepared?.durability(state).await?.build() })
    }
}

impl DurableBackendRegistration for Claude {
    fn checkpoint_format(&self) -> Option<Arc<dyn CheckpointFormat>> {
        Some(Arc::new(ClaudeCheckpointFormat))
    }

    fn build_durable(
        &self,
        request: BackendRequest,
        state: DurableSession,
    ) -> BackendFuture<AgentResult<(Agent, AgentEvents)>> {
        Agent::builder(self.clone()).build_durable(request, state)
    }
}

#[derive(Clone)]
enum KeptStep {
    Begun(Arc<str>),
    Notice(Arc<Value>),
    Completed(Arc<RawValue>),
}

#[derive(Default)]
pub(super) struct KeptSteps(nanocode_sync::AtomMap<(String, String), KeptStep>);

impl KeptSteps {
    pub(super) fn begin(
        &self,
        id: &str,
        step_id: String,
        kind: &str,
        input: Option<Value>,
    ) -> AgentResult<Step> {
        let key = (id.to_owned(), step_id);
        let notice = input.filter(|_| kind == "developer_notice").map(Arc::new);
        let kept = self.0.update(|kept| {
            let found = kept.get(&key).cloned();
            if found.is_none() {
                if let Some(notice) = &notice {
                    kept.insert(key.clone(), KeptStep::Notice(Arc::clone(notice)));
                } else if kind == "tool" {
                    kept.insert(key.clone(), KeptStep::Begun(Arc::from(kind)));
                }
            }
            found
        });
        match kept {
            None | Some(KeptStep::Notice(_)) => Ok(Step::Execute),
            Some(KeptStep::Begun(begun)) if *begun == *kind => Ok(Step::Interrupted),
            Some(KeptStep::Begun(begun)) => Err(agent_error(Error::InvalidState(format!(
                "step `{}` began as {begun} and again as {kind}",
                key.1
            )))),
            Some(KeptStep::Completed(output)) => serde_json::from_str(output.get())
                .map(Step::Replay)
                .map_err(|error| agent_error(Error::InvalidPayload(error))),
        }
    }

    pub(super) fn begin_encoded(
        &self,
        id: &str,
        step_id: String,
        kind: &str,
        input: Option<&RawValue>,
    ) -> AgentResult<Step> {
        let parsed = input
            .filter(|_| kind == "developer_notice")
            .map(|raw| serde_json::from_str(raw.get()))
            .transpose()
            .map_err(|error| agent_error(Error::InvalidPayload(error)))?;
        self.begin(id, step_id, kind, parsed)
    }

    pub(super) fn complete(&self, id: &str, step_id: String, output: Arc<RawValue>) {
        let key = (id.to_owned(), step_id);
        self.0.update(|kept| {
            if !matches!(kept.get(&key), Some(KeptStep::Notice(_))) {
                kept.insert(key.clone(), KeptStep::Completed(Arc::clone(&output)));
            }
        });
    }

    pub(super) fn complete_value(
        &self,
        id: &str,
        step_id: String,
        output: &Value,
    ) -> AgentResult<()> {
        let output = serde_json::value::to_raw_value(output)
            .map_err(|error| agent_error(Error::InvalidPayload(error)))?;
        self.complete(id, step_id, Arc::from(output));
        Ok(())
    }

    pub(super) fn keep_writes(&self, id: &str, writes: Vec<JournalWrite>) -> AgentResult<()> {
        for write in writes {
            match write {
                JournalWrite::Complete {
                    step_id, output, ..
                } => self.complete(id, step_id, Arc::from(output)),
                JournalWrite::Advance(_) => {
                    return Err(agent_error(Error::InvalidState(
                        "a facts-only Claude execution holds its continuation in memory".to_owned(),
                    )));
                }
            }
        }
        Ok(())
    }

    pub(super) fn commit_writes(
        &self,
        id: &str,
        writes: Vec<JournalWrite>,
        begin: Option<BeginRequest<'_>>,
        parse_notice: bool,
    ) -> AgentResult<Option<Step>> {
        self.keep_writes(id, writes)?;
        begin
            .map(|begin| {
                let input = parse_notice.then_some(&*begin.input);
                self.begin_encoded(id, begin.step_id, &begin.kind, input)
            })
            .transpose()
    }

    pub(super) fn any(&self, id: &str) -> bool {
        self.0
            .update(|kept| kept.iter().any(|((operation, _), _)| operation == id))
    }

    pub(super) fn forget(&self, id: &str) {
        if self.any(id) {
            self.0
                .update(|kept| kept.retain(|(operation, _), _| operation != id));
        }
    }

    pub(super) fn passed(&self, id: &str, round: u32) {
        let is_passed = |step: &str| {
            step.strip_prefix("tool-")
                .and_then(|s| s.split_once('-'))
                .and_then(|(index, _)| index.parse::<u32>().ok())
                .is_some_and(|index| index < round)
        };
        self.0.update(|kept| {
            kept.retain(|(operation, step), kept| {
                operation != id || matches!(kept, KeptStep::Notice(_)) || !is_passed(step)
            });
        });
    }

    pub(super) fn notices(&self, id: &str) -> AgentResult<Vec<(String, String)>> {
        let mut notices = self.0.update(|kept| {
            kept.iter()
                .filter(|((operation, _), _)| operation == id)
                .filter_map(|((_, step), kept)| match kept {
                    KeptStep::Notice(notice) => Some((step.clone(), Arc::clone(notice))),
                    _ => None,
                })
                .collect::<Vec<_>>()
        });
        nanocode_sync::sort::insertion_by(&mut notices, |(left, _), (right, _)| left.cmp(right));
        notices
            .into_iter()
            .map(|(_, notice)| {
                serde_json::from_value((*notice).clone())
                    .map_err(|error| agent_error(Error::InvalidPayload(error)))
            })
            .collect()
    }
}

pub(super) fn resumed_slot(slot: &nanocode_sync::Slot<(String, u32)>, id: &str) -> Option<u32> {
    let (turn, calls) = slot.take()?;
    if turn == id {
        return Some(calls);
    }
    slot.put((turn, calls));
    None
}

pub(super) fn resend_limit(log: &dyn FactLog) -> AgentResult<Option<usize>> {
    log.resend_turns()
        .map(|turns| {
            let turns = if crate::sim::mutated(crate::sim::Mutation::ReceiptsBelowWindow) {
                turns.saturating_sub(1)
            } else {
                turns
            };
            usize::try_from(turns).map_err(|_| {
                agent_error(Error::InvalidState(format!(
                    "a resend window of {turns} turns does not fit in memory"
                )))
            })
        })
        .transpose()
}

pub(super) enum HeldSteer {
    Placed(String),
    Unplaced(String),
    Seen,
}

pub(super) fn same_json(left: &str, right: &str) -> bool {
    left == right
        || serde_json::from_str::<Value>(left)
            .ok()
            .zip(serde_json::from_str::<Value>(right).ok())
            .is_some_and(|(left, right)| left == right)
}

pub(super) fn raw_input(json: &str) -> AgentResult<Box<RawValue>> {
    serde_json::from_str(json).map_err(|error| NanocodeError::InvalidRequest(error.to_string()))
}

pub(super) async fn held_steer(
    facts: &ClaudeFacts,
    message_id: &str,
) -> AgentResult<Option<HeldSteer>> {
    if crate::sim::mutated(crate::sim::Mutation::FactsSteerFoldIgnored) {
        return Ok(None);
    }
    let id = message_id.to_owned();
    let folded = facts
        .read(move |fold| {
            fold.steer(&id).map(|receipt| match receipt {
                SteerReceipt::Placed(input) => HeldSteer::Placed(input.to_owned()),
                SteerReceipt::Unplaced(input) => HeldSteer::Unplaced(input.to_owned()),
            })
        })
        .await?;
    if folded.is_some() {
        return Ok(folded);
    }
    let seen = facts
        .holds(InputKind::Steer {
            message_id: Some(message_id.to_owned()),
        })
        .await?;
    Ok(seen.then_some(HeldSteer::Seen))
}

pub(super) fn held_receipt_status(held: Option<HeldSteer>, input_json: &str) -> SteerReceiptStatus {
    match held {
        Some(HeldSteer::Placed(h) | HeldSteer::Unplaced(h)) if same_json(&h, input_json) => {
            SteerReceiptStatus::Accepted
        }
        Some(HeldSteer::Seen) => SteerReceiptStatus::Accepted,
        Some(_) => SteerReceiptStatus::Different,
        None => SteerReceiptStatus::Absent,
    }
}

pub(super) fn steer_status_to_accepted(
    status: SteerReceiptStatus,
    message_id: String,
) -> AgentResult<bool> {
    match status {
        SteerReceiptStatus::Accepted => Ok(true),
        SteerReceiptStatus::Different => Err(agent_error(Error::SteerConflict { message_id })),
        SteerReceiptStatus::Withdrawn => Err(agent_error(Error::SteerWithdrawn { message_id })),
        SteerReceiptStatus::Absent | SteerReceiptStatus::Unknown => Ok(false),
    }
}

pub(super) fn steer_input_fact(
    turn: String,
    message_id: String,
    value: Box<RawValue>,
    metadata: Box<RawValue>,
) -> Fact<Box<RawValue>, super::ClaudeDecision> {
    Fact::Input(Input {
        turn,
        kind: InputKind::Steer {
            message_id: Some(message_id),
        },
        value,
        metadata,
        hand: None,
        first: None,
        session_id: None,
        item_id: None,
    })
}

pub(super) async fn write_steer_fact(
    facts: &ClaudeFacts,
    turn: String,
    message_id: String,
    value: Box<RawValue>,
    after: u32,
) -> AgentResult<()> {
    if message_id.starts_with(COMPLETION_REQUEST_PREFIX)
        || held_steer(facts, &message_id).await?.is_some()
    {
        return Ok(());
    }
    let metadata =
        raw_input(&serde_json::json!({ PENDING_AFTER: after, MOVED: true }).to_string())?;
    facts
        .commit(steer_input_fact(turn, message_id, value, metadata))
        .await?;
    Ok(())
}

pub(super) fn dbg_err(error: impl std::fmt::Debug) -> String {
    format!("{error:?}")
}

pub(super) fn wire_headers(wire: &PreparedWire, session_id: &str) -> Result<HeaderMap, String> {
    let mut headers = messages_headers(HeaderMap::new(), wire, None, session_id, false)
        .map_err(|error| error.to_string())?;
    headers
        .entry("anthropic-version")
        .or_insert(HeaderValue::from_static(ANTHROPIC_VERSION));
    headers.append(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    Ok(headers)
}
