use std::{
    collections::{HashMap, VecDeque},
    future::ready,
    sync::Arc,
};

use nanocode_agent_core::{
    NanocodeError, Result as AgentResult, SteerReceiptStatus,
    backend::{BackendFuture, ChildJournalStore},
};
use serde_json::{Value, value::RawValue};

use crate::{
    ClaudeBuilder,
    durability_rt::{
        CheckpointFormat, DurableAgentExt, DurableSession, Error, SharedStore, agent_error,
        agent_store_error, facts::fold_facts,
    },
    execution::{
        Admission as ClaudeAdmission, BeginRequest, ClaudeExecutionPolicy, ClaudeSteer,
        EncodedState, JournalWrite, PolicyFuture, Settlement, Step,
    },
};

mod common;
mod extract;
mod facts;
pub(crate) mod fold;
mod resume;
mod spliced;
pub(crate) mod v7;

pub use common::forget_templates;
pub(crate) use common::{Prefix, Referenced, content_ref, prefix};
pub use extract::ClaudeExtract;
pub use facts::ClaudeFacts;
pub use fold::{ClaudeCourse, ClaudeDecision, ClaudeFold};
pub(crate) use fold::{
    ColdBlock, Rendering, Restored, RestoredMessage, Standing, tool_output, tool_output_raw,
};
#[cfg(not(target_family = "wasm"))]
pub use fold::{check_spliced_wire_body_literal, check_spliced_wire_system_notes};
pub use resume::{Resumed, pending_wire, recovered, recovered_session, resumed, resumed_wire};
pub use spliced::{spliced, spliced_resumable, spliced_session};

pub struct ClaudeCheckpointFormat;

impl CheckpointFormat for ClaudeCheckpointFormat {}

impl DurableAgentExt for ClaudeBuilder {
    async fn durability(self, state: DurableSession) -> AgentResult<Self> {
        let state_id = state.state_id().to_owned();
        let logs = state.facts().ok_or_else(|| {
            agent_error(Error::InvalidState(
                "a facts-only durable session keeps a fact log".to_owned(),
            ))
        })?;
        let log = logs.scoped(&state_id, true);
        let bounded = state.memory_budget().is_some_and(|b| b.is_bounded());
        let limit = common::resend_limit(&*log)?;
        let folded = fold_facts::<ClaudeFold>(&*log)
            .await
            .map_err(agent_store_error)?;
        let restored = folded.state().restored();
        let standing = folded.state().standing();
        let empty = folded.seq() == 0;
        let facts =
            ClaudeFacts::opened_folded(log, true, bounded, (!empty).then_some(folded), empty)?;
        let journal = nanocode_agent_core::backend::ChildJournal::new(Arc::new(NoopChildJournal));
        let policy = Arc::new(ClaudeExecution {
            state_id,
            store: state.shared_store(),
            scratch: nanocode_sync::Atom::new(ScratchInner::new(limit)),
            facts,
            resumes: nanocode_sync::Slot::new(restored.open.clone()),
            pending: nanocode_sync::Slot::new(Some(restored.steers.clone())),
            kept: common::KeptSteps::default(),
        });
        let execution = Arc::clone(&policy);
        let (builder, synced, synced_stamp) = self
            .child_journal(journal)
            .folded_execution_policy(policy, restored)?;
        execution.facts.seed_synced(synced_stamp, synced);
        Ok(builder.folded_standing(standing))
    }
}

struct NoopChildJournal;

impl ChildJournalStore for NoopChildJournal {
    fn pending_turn(&self, _: String) -> BackendFuture<std::io::Result<Option<(String, Value)>>> {
        Box::pin(ready(Ok(None)))
    }
    fn cancelled_turns(
        &self,
        _: String,
        _: Vec<String>,
    ) -> BackendFuture<std::io::Result<Vec<String>>> {
        Box::pin(ready(Ok(Vec::new())))
    }
    fn load(&self) -> BackendFuture<std::io::Result<Option<String>>> {
        Box::pin(ready(Ok(None)))
    }
    fn save(&self, _: String, _: Vec<(Arc<str>, Arc<str>)>) -> BackendFuture<std::io::Result<()>> {
        Box::pin(ready(Ok(())))
    }
    fn save_deferred(
        &self,
    ) -> BackendFuture<std::io::Result<Option<nanocode_agent_core::backend::DeferredJournal>>> {
        Box::pin(ready(Ok(None)))
    }
    fn load_record(&self, _: String) -> BackendFuture<std::io::Result<String>> {
        Box::pin(ready(Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "child journal record unavailable",
        ))))
    }
    fn load_records(&self, _: Vec<String>) -> BackendFuture<std::io::Result<Vec<String>>> {
        Box::pin(ready(Ok(Vec::new())))
    }
    fn record_child(
        &self,
        _: nanocode_agent_core::SessionCheckpoint,
    ) -> BackendFuture<std::io::Result<()>> {
        Box::pin(ready(Ok(())))
    }
    fn flush(&self) -> BackendFuture<std::io::Result<()>> {
        Box::pin(ready(Ok(())))
    }
    fn records_children(&self) -> bool {
        false
    }
    fn verifies_records(&self) -> bool {
        false
    }
    fn keeps_only_facts(&self) -> bool {
        true
    }
}

#[derive(Clone)]
enum OpStatus {
    Pending,
    Completed { output: Value },
    Failed { error: String },
    Cancelled,
}

impl OpStatus {
    const fn is_terminal(&self) -> bool {
        !matches!(self, Self::Pending)
    }
}

#[derive(Clone)]
struct ScratchSteer {
    message_id: Option<String>,
    accepted_after_model_call_index: u32,
    model_call_index: Option<u32>,
    input_json: String,
    withdrawn: bool,
}

#[derive(Clone)]
struct SteerReceipt {
    identity: String,
    withdrawn: bool,
    read: bool,
}

#[derive(Clone)]
struct ScratchOp {
    input: Value,
    status: OpStatus,
    claimed: bool,
    running: bool,
    steers: Vec<ScratchSteer>,
    steer_receipts: HashMap<String, SteerReceipt>,
}

#[derive(Clone)]
struct ScratchInner {
    ops: HashMap<String, ScratchOp>,
    order: VecDeque<String>,
    limit: Option<usize>,
    pruned: bool,
}

fn check_running(id: &str, op: &ScratchOp) -> Result<(), Error> {
    let operation_id = id.to_owned();
    if !op.claimed {
        return Err(Error::OperationNotClaimed { operation_id });
    }
    if op.status.is_terminal() {
        return Err(Error::OperationTerminal { operation_id });
    }
    if !op.running {
        return Err(Error::AttemptNotStarted { operation_id });
    }
    Ok(())
}

impl ScratchInner {
    fn new(limit: Option<usize>) -> Self {
        Self {
            ops: HashMap::new(),
            order: VecDeque::new(),
            limit,
            pruned: false,
        }
    }

    fn first_pending(&self, unclaimed_only: bool) -> Option<&str> {
        self.order.iter().find_map(|id| {
            let op = self.ops.get(id)?;
            (!op.status.is_terminal() && (!unclaimed_only || !op.claimed)).then_some(id.as_str())
        })
    }

    fn prune(&mut self) {
        let Some(limit) = self.limit else {
            return;
        };
        let mut terminal = self
            .order
            .iter()
            .filter(|id| self.ops.get(*id).is_some_and(|op| op.status.is_terminal()))
            .count();
        if terminal <= limit {
            return;
        }
        let mut kept = VecDeque::with_capacity(self.order.len());
        while let Some(id) = self.order.pop_front() {
            if terminal > limit && self.ops.get(&id).is_some_and(|op| op.status.is_terminal()) {
                self.ops.remove(&id);
                terminal -= 1;
                self.pruned = true;
            } else {
                kept.push_back(id);
            }
        }
        self.order = kept;
    }

    fn require_running(&self, id: &str) -> Result<&ScratchOp, Error> {
        let op = self
            .ops
            .get(id)
            .ok_or_else(|| Error::InvalidState(format!("operation `{id}` was not accepted")))?;
        check_running(id, op)?;
        Ok(op)
    }

    fn require_running_mut(&mut self, id: &str) -> Result<&mut ScratchOp, Error> {
        let op = self
            .ops
            .get_mut(id)
            .ok_or_else(|| Error::InvalidState(format!("operation `{id}` was not accepted")))?;
        check_running(id, op)?;
        Ok(op)
    }

    fn begin_attempt(&mut self, id: &str) -> Result<(), Error> {
        if let Some(pending_id) = self.first_pending(false)
            && pending_id != id
        {
            return Err(Error::OperationBlocked {
                operation_id: id.to_owned(),
                pending_id: pending_id.to_owned(),
            });
        }
        let op = self
            .ops
            .get_mut(id)
            .ok_or_else(|| Error::InvalidState(format!("operation `{id}` was not accepted")))?;
        let operation_id = id.to_owned();
        if !op.claimed {
            return Err(Error::OperationNotClaimed { operation_id });
        }
        if op.status.is_terminal() {
            return Err(Error::OperationTerminal { operation_id });
        }
        if op.running {
            return Err(Error::AttemptActive { operation_id });
        }
        op.running = true;
        Ok(())
    }

    fn settle(&mut self, id: &str, status: Option<OpStatus>, mark_read: bool) -> Result<(), Error> {
        let op = self.require_running_mut(id)?;
        if mark_read {
            for steer in &op.steers {
                if !steer.withdrawn
                    && steer.model_call_index.is_some()
                    && let Some(mid) = &steer.message_id
                    && let Some(receipt) = op.steer_receipts.get_mut(mid)
                {
                    receipt.read = true;
                }
            }
        }
        let terminal = status.is_some();
        if let Some(status) = status {
            op.status = status;
        }
        op.claimed = false;
        op.running = false;
        if terminal {
            self.prune();
        }
        Ok(())
    }

    fn admit(
        &mut self,
        id: String,
        input: Value,
        automatic: bool,
    ) -> Result<(String, ClaudeAdmission), Error> {
        if automatic && let Some(pending_id) = self.first_pending(true).map(str::to_owned) {
            if self.ops.get(&pending_id).map(|op| &op.input) != Some(&input) {
                return Err(Error::OperationBlocked {
                    operation_id: id,
                    pending_id,
                });
            }
            if let Some(op) = self.ops.get_mut(&pending_id) {
                op.claimed = true;
            }
            return Ok((pending_id, ClaudeAdmission::Resume));
        }
        if let Some(op) = self.ops.get_mut(&id) {
            if op.input != input {
                return Err(Error::OperationConflict { operation_id: id });
            }
            if op.claimed {
                return Err(Error::OperationActive { operation_id: id });
            }
            let admission = match &op.status {
                OpStatus::Pending => {
                    op.claimed = true;
                    ClaudeAdmission::Resume
                }
                OpStatus::Completed { output } => ClaudeAdmission::Completed {
                    checkpoint: Value::Null,
                    output: output.clone(),
                },
                OpStatus::Failed { error } => ClaudeAdmission::Failed {
                    checkpoint: Value::Null,
                    error: error.clone(),
                },
                OpStatus::Cancelled => ClaudeAdmission::Cancelled,
            };
            return Ok((id, admission));
        }
        if let Some(pending_id) = self.first_pending(true).map(str::to_owned) {
            return Err(Error::OperationBlocked {
                operation_id: id,
                pending_id,
            });
        }
        self.order.push_back(id.clone());
        self.ops.insert(
            id.clone(),
            ScratchOp {
                input,
                status: OpStatus::Pending,
                claimed: true,
                running: false,
                steers: Vec::new(),
                steer_receipts: HashMap::new(),
            },
        );
        Ok((id, ClaudeAdmission::Execute))
    }

    fn accept_steer(
        &mut self,
        id: &str,
        message_id: Option<String>,
        after: u32,
        identity: String,
        input_json: String,
    ) -> Result<Option<u32>, Error> {
        let op = self.require_running_mut(id)?;
        if let Some(mid) = &message_id
            && let Some(receipt) = op.steer_receipts.get(mid)
        {
            if receipt.identity != identity {
                return Err(Error::SteerConflict {
                    message_id: mid.clone(),
                });
            }
            if receipt.withdrawn {
                return Err(Error::SteerWithdrawn {
                    message_id: mid.clone(),
                });
            }
            return Ok(None);
        }
        let index = u32::try_from(op.steers.len())
            .ok()
            .and_then(|len| len.checked_add(1))
            .ok_or_else(|| Error::SteerRangeExhausted {
                operation_id: id.to_owned(),
            })?;
        if let Some(mid) = &message_id {
            op.steer_receipts.insert(
                mid.clone(),
                SteerReceipt {
                    identity,
                    withdrawn: false,
                    read: false,
                },
            );
        }
        op.steers.push(ScratchSteer {
            message_id,
            accepted_after_model_call_index: after,
            model_call_index: None,
            input_json,
            withdrawn: false,
        });
        Ok(Some(index))
    }

    fn steer_receipt(&self, message_id: &str, identity: &str) -> SteerReceiptStatus {
        let mut saw_withdrawn = false;
        for op in self.ops.values() {
            let Some(receipt) = op.steer_receipts.get(message_id) else {
                continue;
            };
            if receipt.identity != identity {
                return SteerReceiptStatus::Different;
            }
            if receipt.withdrawn {
                saw_withdrawn = true;
                continue;
            }
            return SteerReceiptStatus::Accepted;
        }
        if saw_withdrawn {
            SteerReceiptStatus::Withdrawn
        } else if self.pruned {
            SteerReceiptStatus::Unknown
        } else {
            SteerReceiptStatus::Absent
        }
    }

    fn carried(&self, id: &str, message_id: &str, identity: &str) -> Result<bool, Error> {
        let mut known = false;
        for (op_id, op) in &self.ops {
            let Some(receipt) = op.steer_receipts.get(message_id) else {
                continue;
            };
            if receipt.identity != identity {
                return Err(Error::SteerConflict {
                    message_id: message_id.to_owned(),
                });
            }
            if op_id == id {
                if receipt.withdrawn {
                    return Err(Error::SteerWithdrawn {
                        message_id: message_id.to_owned(),
                    });
                }
                return Ok(false);
            }
            if receipt.read {
                return Ok(false);
            }
            known = true;
        }
        if !known && self.pruned {
            return Err(Error::SteerUnknown {
                message_id: message_id.to_owned(),
            });
        }
        Ok(true)
    }

    fn withdraw_steer(&mut self, id: &str, index: u32) -> Result<(), Error> {
        let op = self.require_running_mut(id)?;
        if let Some(steer) = index
            .checked_sub(1)
            .and_then(|i| op.steers.get_mut(i as usize))
        {
            steer.withdrawn = true;
            if let Some(mid) = &steer.message_id
                && let Some(receipt) = op.steer_receipts.get_mut(mid)
            {
                receipt.withdrawn = true;
            }
        }
        Ok(())
    }

    fn bind_steers(
        &mut self,
        id: &str,
        steers: std::ops::RangeInclusive<u32>,
        boundary: u32,
        reconciles: bool,
    ) -> AgentResult<Vec<(String, Box<RawValue>, u32)>> {
        let mut newly_bound = Vec::new();
        let op = self.require_running_mut(id).map_err(agent_error)?;
        for index in steers {
            let Some(steer) = index
                .checked_sub(1)
                .and_then(|i| op.steers.get_mut(i as usize))
            else {
                continue;
            };
            if steer.withdrawn || steer.model_call_index.is_some() {
                continue;
            }
            steer.model_call_index = Some(boundary);
            if let Some(mid) = &steer.message_id {
                if let Some(receipt) = op.steer_receipts.get_mut(mid) {
                    receipt.read = true;
                }
                if reconciles {
                    newly_bound.push((
                        mid.clone(),
                        common::raw_input(&steer.input_json)?,
                        steer.accepted_after_model_call_index,
                    ));
                }
            }
        }
        Ok(newly_bound)
    }

    fn cancel_unstarted(&mut self, id: &str) -> bool {
        let Some(op) = self.ops.get_mut(id) else {
            return false;
        };
        if !op.claimed || op.status.is_terminal() {
            return false;
        }
        op.status = OpStatus::Cancelled;
        op.claimed = false;
        op.running = false;
        self.prune();
        true
    }
}

struct ClaudeExecution {
    state_id: String,
    store: SharedStore,
    scratch: nanocode_sync::Atom<ScratchInner>,
    facts: ClaudeFacts,
    resumes: nanocode_sync::Slot<(String, u32)>,
    pending: nanocode_sync::Slot<Vec<(String, fold::PendingSteer)>>,
    kept: common::KeptSteps,
}

fn canonical_json(json: &str) -> AgentResult<String> {
    let value: Value = serde_json::from_str(json)
        .map_err(|error| NanocodeError::InvalidRequest(error.to_string()))?;
    serde_json::to_string(&value).map_err(|error| NanocodeError::InvalidRequest(error.to_string()))
}

impl ClaudeExecutionPolicy for ClaudeExecution {
    fn state_id(&self) -> &str {
        &self.state_id
    }

    fn admit(
        &self,
        id: String,
        input: Value,
        automatic: bool,
    ) -> PolicyFuture<'_, (String, ClaudeAdmission)> {
        Box::pin(async move {
            self.scratch
                .modify(|s| s.admit(id.clone(), input.clone(), automatic))
                .map_err(agent_error)
        })
    }

    fn begin_attempt(&self, id: String) -> PolicyFuture<'_, ()> {
        Box::pin(async move {
            self.scratch
                .modify(|s| s.begin_attempt(&id))
                .map_err(agent_error)
        })
    }

    fn supports_steering(&self) -> bool {
        true
    }

    fn identified_steer_accepted(
        &self,
        message_id: String,
        identity_json: String,
        input_json: String,
    ) -> PolicyFuture<'_, bool> {
        Box::pin(async move {
            let status = self
                .steer_receipt(message_id.clone(), identity_json, input_json)
                .await?;
            common::steer_status_to_accepted(status, message_id)
        })
    }

    fn unfinished_operation(&self, id: String) -> PolicyFuture<'_, bool> {
        Box::pin(async move {
            Ok(self
                .scratch
                .read(|s| s.ops.get(&id).is_some_and(|op| !op.status.is_terminal())))
        })
    }

    fn steer_receipt(
        &self,
        message_id: String,
        _identity_json: String,
        input_json: String,
    ) -> PolicyFuture<'_, SteerReceiptStatus> {
        Box::pin(async move {
            let identity = canonical_json(&input_json)?;
            let status = self
                .scratch
                .read(|s| s.steer_receipt(&message_id, &identity));
            if !matches!(
                status,
                SteerReceiptStatus::Absent | SteerReceiptStatus::Unknown
            ) {
                return Ok(status);
            }
            Ok(common::held_receipt_status(
                common::held_steer(&self.facts, &message_id).await?,
                &input_json,
            ))
        })
    }

    fn accept_steer(
        &self,
        id: String,
        message_id: Option<String>,
        after: u32,
        _identity_json: String,
        input_json: String,
    ) -> PolicyFuture<'_, Option<u32>> {
        Box::pin(async move {
            let input = common::raw_input(&input_json)?;
            let identity = canonical_json(&input_json)?;
            let accepted = self
                .scratch
                .modify(|s| {
                    s.accept_steer(
                        &id,
                        message_id.clone(),
                        after,
                        identity.clone(),
                        input_json.clone(),
                    )
                })
                .map_err(agent_error)?;
            if let Some(message_id) = message_id
                && self.facts.reconciles()
                && accepted.is_some()
            {
                common::write_steer_fact(&self.facts, id, message_id, input, after).await?;
            }
            Ok(accepted)
        })
    }

    fn carry_steers(
        &self,
        id: String,
        steers: Vec<(String, String, String)>,
    ) -> PolicyFuture<'_, Vec<Option<(u32, u32)>>> {
        Box::pin(async move {
            let mut prepared = Vec::with_capacity(steers.len());
            for (mid, _, input_json) in steers {
                let identity = canonical_json(&input_json)?;
                let input = common::raw_input(&input_json)?;
                let folded = common::held_steer(&self.facts, &mid).await?;
                prepared.push((mid, identity, input_json, input, folded));
            }
            let (results, to_write) = self
                .scratch
                .modify(|s| {
                    s.require_running(&id)?;
                    let mut results = Vec::with_capacity(prepared.len());
                    let mut to_write = Vec::new();
                    for (mid, identity, input_json, input, folded) in &prepared {
                        match folded {
                            Some(common::HeldSteer::Placed(h) | common::HeldSteer::Unplaced(h))
                                if !common::same_json(h, input_json) =>
                            {
                                return Err(Error::SteerConflict {
                                    message_id: mid.clone(),
                                });
                            }
                            Some(common::HeldSteer::Placed(_) | common::HeldSteer::Seen)
                                if !crate::sim::mutated(
                                    crate::sim::Mutation::FactsPlacedSteerCarried,
                                ) =>
                            {
                                results.push(None);
                                continue;
                            }
                            _ => {}
                        }
                        if !s.carried(&id, mid, identity)? {
                            results.push(None);
                            continue;
                        }
                        if let Some(idx) = s.accept_steer(
                            &id,
                            Some(mid.clone()),
                            0,
                            identity.clone(),
                            input_json.clone(),
                        )? {
                            to_write.push((mid.clone(), input.clone(), 0));
                            results.push(Some((idx, 0)));
                        } else {
                            results.push(None);
                        }
                    }
                    Ok((results, to_write))
                })
                .map_err(agent_error)?;
            if self.facts.reconciles() {
                for (mid, input, after) in to_write {
                    common::write_steer_fact(&self.facts, id.clone(), mid, input, after).await?;
                }
            }
            Ok(results)
        })
    }

    fn retained_steers(&self, id: String) -> PolicyFuture<'_, Vec<ClaudeSteer>> {
        Box::pin(async move {
            let prepared = self
                .pending
                .take()
                .unwrap_or_default()
                .into_iter()
                .filter(|(_, steer)| steer.turn == id)
                .map(|(mid, steer)| Ok((mid, canonical_json(&steer.input)?, steer)))
                .collect::<AgentResult<Vec<_>>>()?;
            self.scratch
                .modify(|s| {
                    for (mid, identity, steer) in &prepared {
                        s.accept_steer(
                            &id,
                            Some(mid.clone()),
                            steer.after,
                            identity.clone(),
                            steer.input.clone(),
                        )?;
                    }
                    Ok(s.require_running(&id)?
                        .steers
                        .iter()
                        .enumerate()
                        .filter(|(_, steer)| !steer.withdrawn)
                        .map(|(offset, steer)| ClaudeSteer {
                            message_id: steer.message_id.clone(),
                            index: offset as u32 + 1,
                            accepted_after_model_call_index: steer.accepted_after_model_call_index,
                            model_call_index: steer.model_call_index,
                            input_json: steer.input_json.clone(),
                        })
                        .collect())
                })
                .map_err(agent_error)
        })
    }

    fn withdraw_steer(&self, id: String, index: u32) -> PolicyFuture<'_, ()> {
        Box::pin(async move {
            self.scratch
                .modify(|s| s.withdraw_steer(&id, index))
                .map_err(agent_error)
        })
    }

    fn bind_steer(&self, id: String, index: u32, boundary: u32) -> PolicyFuture<'_, ()> {
        self.bind_steers(id, index..=index, boundary)
    }

    fn bind_steers(
        &self,
        id: String,
        steers: std::ops::RangeInclusive<u32>,
        boundary: u32,
    ) -> PolicyFuture<'_, ()> {
        Box::pin(async move {
            let reconciles = self.facts.reconciles();
            let newly_bound = self
                .scratch
                .modify(|s| s.bind_steers(&id, steers.clone(), boundary, reconciles))?;
            for (mid, input, after) in newly_bound {
                common::write_steer_fact(&self.facts, id.clone(), mid, input, after).await?;
            }
            Ok(())
        })
    }

    fn continuation(&self, _: String) -> PolicyFuture<'_, Option<Value>> {
        Box::pin(ready(Ok(None)))
    }
    fn advance(&self, _: String, _: Value) -> PolicyFuture<'_, ()> {
        Box::pin(ready(Ok(())))
    }
    fn advance_encoded(&self, _: String, _: Box<RawValue>) -> PolicyFuture<'_, ()> {
        Box::pin(ready(Ok(())))
    }
    fn begin_step(
        &self,
        id: String,
        step_id: String,
        kind: String,
        input: Value,
    ) -> PolicyFuture<'_, Step> {
        Box::pin(ready(self.kept.begin(&id, step_id, &kind, Some(input))))
    }
    fn begin_step_encoded(
        &self,
        id: String,
        step_id: String,
        kind: String,
        input: Box<RawValue>,
    ) -> PolicyFuture<'_, Step> {
        Box::pin(ready(self.kept.begin_encoded(
            &id,
            step_id,
            &kind,
            Some(&*input),
        )))
    }
    fn commit_writes<'a>(
        &'a self,
        id: String,
        writes: Vec<JournalWrite>,
        begin: Option<BeginRequest<'a>>,
    ) -> PolicyFuture<'a, Option<Step>> {
        Box::pin(ready(self.kept.commit_writes(&id, writes, begin, true)))
    }
    fn complete_step(&self, id: String, step_id: String, output: Value) -> PolicyFuture<'_, ()> {
        Box::pin(ready(self.kept.complete_value(&id, step_id, &output)))
    }
    fn complete(&self, id: String, _: Value, output: Value) -> PolicyFuture<'_, ()> {
        Box::pin(async move {
            self.kept.forget(&id);
            self.scratch
                .modify(|s| {
                    s.settle(
                        &id,
                        Some(OpStatus::Completed {
                            output: output.clone(),
                        }),
                        true,
                    )
                })
                .map_err(agent_error)
        })
    }
    fn fail(&self, id: String, _: Value, error: String) -> PolicyFuture<'_, ()> {
        Box::pin(async move {
            self.kept.forget(&id);
            self.scratch
                .modify(|s| {
                    s.settle(
                        &id,
                        Some(OpStatus::Failed {
                            error: error.clone(),
                        }),
                        false,
                    )
                })
                .map_err(agent_error)
        })
    }
    fn fail_attempt(&self, id: String, _: Value, _: String) -> PolicyFuture<'_, ()> {
        Box::pin(async move {
            self.scratch
                .modify(|s| s.settle(&id, None, false))
                .map_err(agent_error)
        })
    }
    fn cancel(&self, id: String, _: Value) -> PolicyFuture<'_, ()> {
        Box::pin(async move {
            self.kept.forget(&id);
            self.scratch
                .modify(|s| s.settle(&id, Some(OpStatus::Cancelled), false))
                .map_err(agent_error)
        })
    }
    fn settle_encoded(
        &self,
        id: String,
        _: EncodedState,
        settlement: Settlement,
    ) -> PolicyFuture<'_, ()> {
        Box::pin(async move {
            match settlement {
                Settlement::Complete(output) => {
                    let output: Value =
                        serde_json::from_str(output.get()).map_err(crate::agent::provider_error)?;
                    self.complete(id, Value::Null, output).await
                }
                Settlement::Fail(error) => self.fail(id, Value::Null, error).await,
                Settlement::FailAttempt(error) => self.fail_attempt(id, Value::Null, error).await,
                Settlement::Cancel => self.cancel(id, Value::Null).await,
            }
        })
    }
    fn journals_continuation(&self) -> bool {
        false
    }
    fn passed(&self, id: &str, round: u32) {
        self.kept.passed(id, round);
    }
    fn resumed(&self, id: &str) -> Option<u32> {
        common::resumed_slot(&self.resumes, id)
    }
    fn cancel_unstarted(&self, id: String) -> PolicyFuture<'_, bool> {
        Box::pin(async move {
            Ok(!self.kept.any(&id) && self.scratch.update(|s| s.cancel_unstarted(&id)))
        })
    }
    fn release(&self, id: String) -> PolicyFuture<'_, ()> {
        Box::pin(async move {
            self.scratch.update(|s| {
                if let Some(op) = s.ops.get_mut(&id) {
                    op.claimed = false;
                    op.running = false;
                }
            });
            Ok(())
        })
    }
    fn shutdown(&self) -> PolicyFuture<'_, ()> {
        Box::pin(async move { self.facts.close().await })
    }
    fn checkpoint(&self, _: Value) -> PolicyFuture<'_, ()> {
        Box::pin(ready(Ok(())))
    }
    fn snapshot_due(&self, gates: u64, bytes: u64) -> PolicyFuture<'_, bool> {
        Box::pin(async move { self.facts.snapshot_due(gates, bytes).await })
    }
    fn snapshot(&self) -> PolicyFuture<'_, bool> {
        Box::pin(async move { self.facts.snapshot().await })
    }
    fn developer_notices(&self, id: String) -> PolicyFuture<'_, Vec<(String, String)>> {
        Box::pin(ready(self.kept.notices(&id)))
    }
    fn facts(&self) -> Option<&ClaudeFacts> {
        Some(&self.facts)
    }
    fn facts_store(&self) -> Option<SharedStore> {
        Some(self.store.clone())
    }
}
