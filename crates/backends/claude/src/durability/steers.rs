use std::{collections::BTreeSet, ops::RangeInclusive};

use nanocode_agent_core::{Result as AgentResult, SteerReceiptStatus};
use nanocode_durability::{
    BeginStep, DurableOwner, EncodedPayload, Error, StepRecovery, agent_error,
    facts::{COMPLETION_REQUEST_PREFIX, InputKind},
};
use serde_json::{Value, value::RawValue};

use super::{
    ClaudeFacts,
    common::{
        HeldSteer, held_receipt_status, held_steer, raw_input, same_json, steer_input_fact,
        write_steer_fact,
    },
};

const fn unheld(status: SteerReceiptStatus) -> bool {
    matches!(
        status,
        SteerReceiptStatus::Absent | SteerReceiptStatus::Unknown
    )
}

async fn resolve_journal(
    owner: &DurableOwner,
    message_id: &str,
    identity_json: &str,
    input_json: &str,
) -> AgentResult<(SteerReceiptStatus, Box<RawValue>, Box<RawValue>)> {
    let input = raw_input(input_json)?;
    let mut journal = owner
        .steer_receipt(message_id.to_owned(), &input)
        .await
        .map_err(agent_error)?;
    let mut identity = input.clone();
    if journal == SteerReceiptStatus::Different && identity_json != input_json {
        let legacy_raw = raw_input(identity_json)?;
        let legacy = owner
            .steer_receipt(message_id.to_owned(), &legacy_raw)
            .await
            .map_err(agent_error)?;
        if legacy != SteerReceiptStatus::Different {
            journal = legacy;
            identity = legacy_raw;
        }
    }
    Ok((journal, identity, input))
}

pub(super) async fn receipt(
    owner: &DurableOwner,
    facts: &ClaudeFacts,
    message_id: String,
    identity_json: String,
    input_json: String,
) -> AgentResult<SteerReceiptStatus> {
    let (journal, _, _) = resolve_journal(owner, &message_id, &identity_json, &input_json).await?;
    if !unheld(journal) {
        return Ok(journal);
    }
    Ok(held_receipt_status(
        held_steer(facts, &message_id).await?,
        &input_json,
    ))
}

pub(super) async fn carry(
    owner: &DurableOwner,
    facts: &ClaudeFacts,
    operation_id: String,
    steers: Vec<(String, String, String)>,
) -> AgentResult<Vec<Option<(u32, u32)>>> {
    let mut carried = Vec::with_capacity(steers.len());
    for (message_id, identity_json, input_json) in steers {
        match held_steer(facts, &message_id).await? {
            Some(HeldSteer::Placed(h) | HeldSteer::Unplaced(h)) if !same_json(&h, &input_json) => {
                return Err(agent_error(Error::SteerConflict { message_id }));
            }
            Some(HeldSteer::Placed(_) | HeldSteer::Seen)
                if !crate::sim::mutated(crate::sim::Mutation::FactsPlacedSteerCarried) =>
            {
                carried.push(None);
                continue;
            }
            _ => {}
        }
        let (journal, identity, input) =
            resolve_journal(owner, &message_id, &identity_json, &input_json).await?;
        if !unheld(journal) {
            let mut known = owner
                .carry_steers(operation_id.clone(), &[(message_id, identity, input)])
                .await
                .map_err(agent_error)?;
            carried.push(known.pop().flatten());
        } else {
            carried.push(
                owner
                    .accept_identified_steer_at(operation_id.clone(), message_id, 0, &input, &input)
                    .await
                    .map_err(agent_error)?,
            );
        }
    }
    Ok(carried)
}

pub(super) async fn consume(owner: &DurableOwner, operation_id: &str) -> AgentResult<()> {
    if crate::sim::mutated(crate::sim::Mutation::FactsSteersUnconsumed) {
        return Ok(());
    }
    let calls: BTreeSet<u32> = owner
        .retained_steers(operation_id.to_owned())
        .await
        .map_err(agent_error)?
        .into_iter()
        .filter_map(|steer| steer.state.model_call_index)
        .collect();
    for call in calls {
        let step_id = format!("model-{call}");
        let begun = owner
            .admit_step(
                operation_id.to_owned(),
                Vec::new(),
                step_id.clone(),
                "model_call".to_owned(),
                EncodedPayload::encode(&Value::Null).map_err(agent_error)?,
                StepRecovery::Rerun,
            )
            .await
            .map_err(agent_error)?;
        if !matches!(begun, BeginStep::Replay(_)) {
            owner
                .complete_step(operation_id.to_owned(), step_id, &Value::Null)
                .await
                .map_err(agent_error)?;
        }
    }
    Ok(())
}

pub(super) async fn write(
    facts: &ClaudeFacts,
    turn: String,
    message_id: String,
    value: Box<RawValue>,
    after: u32,
) -> AgentResult<()> {
    write_steer_fact(facts, turn, message_id, value, after).await
}

pub(super) async fn bind(
    owner: &DurableOwner,
    facts: &ClaudeFacts,
    operation_id: String,
    steers: RangeInclusive<u32>,
    boundary: u32,
) -> AgentResult<()> {
    let bound: Vec<_> = owner
        .retained_steers(operation_id.clone())
        .await
        .map_err(agent_error)?
        .into_iter()
        .filter(|steer| steers.contains(&steer.index))
        .collect();
    owner
        .bind_steers(operation_id.clone(), steers, boundary)
        .await
        .map_err(agent_error)?;
    if crate::sim::mutated(crate::sim::Mutation::FactsSteerUnwritten) {
        return Ok(());
    }
    for steer in bound {
        let Some(message_id) = steer.state.message_id else {
            continue;
        };
        let seen = if !facts.reconciles() || message_id.starts_with(COMPLETION_REQUEST_PREFIX) {
            held_steer(facts, &message_id).await?.is_some()
        } else {
            facts
                .holds(InputKind::Steer {
                    message_id: Some(message_id.clone()),
                })
                .await?
        };
        if seen {
            continue;
        }
        let value = raw_input(steer.state.input.json().map_err(agent_error)?)?;
        facts
            .commit(steer_input_fact(
                operation_id.clone(),
                message_id,
                value,
                raw_input("null")?,
            ))
            .await?;
    }
    Ok(())
}
