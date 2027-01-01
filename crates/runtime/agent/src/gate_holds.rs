use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use nanocode_gates::{GateFactLog, SharedGates};
use nanocode_sync::Atom;
use nanocode_tool_host::{
    effects::{Carried, EffectClass, Effects, RemoteBarrier},
    embedded::HostFuture,
    hold::{Answer, Answered, HoldCall, HoldError, HoldLedger, LedgerError, Resumption, Running},
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::{durability::StoreError, log_common::GateRecord};

const HOLD_RECORD_PREFIX: &str = "nanocode-holds:";

#[derive(Clone, Serialize, Deserialize)]
struct HeldEntry {
    call_id: String,
    tool: String,
    input: Box<RawValue>,
    card: Box<RawValue>,
    turn: Option<String>,
    resolved: bool,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct HoldState {
    holds: BTreeMap<String, HeldEntry>,
    #[serde(default)]
    version: u64,
}

pub struct GateHolds {
    record: GateRecord<HoldState>,
    resolved: Atom<BTreeSet<String>>,
    effects: Arc<Atom<Effects>>,
}

fn journal_err(error: impl std::fmt::Display) -> LedgerError {
    LedgerError::Journal(error.to_string())
}

impl GateHolds {
    pub async fn open(
        facts: Arc<GateFactLog>,
        store: SharedGates,
        session_id: &str,
    ) -> Result<Self, StoreError> {
        Ok(Self {
            record: GateRecord::open(facts, store, HOLD_RECORD_PREFIX, session_id, "hold").await?,
            resolved: Atom::default(),
            effects: Arc::new(Atom::new(Effects::default())),
        })
    }

    pub fn with_effects(mut self, effects: Effects) -> Self {
        self.effects = Arc::new(Atom::new(effects));
        self
    }

    pub fn last_persist_bytes(&self) -> usize {
        self.record.last_persist_bytes()
    }

    pub fn declare(&self, tool: impl Into<String>, class: EffectClass) {
        let tool = tool.into();
        self.effects
            .update(|effects| effects.insert(tool.clone(), class));
    }

    pub fn effect_of(&self, tool: &str) -> EffectClass {
        self.effects.read(|effects| effects.of(tool))
    }

    pub fn uncertain_holds(&self) -> Vec<String> {
        let resolved = self.resolved.get();
        self.record.state.read(|state| {
            state
                .holds
                .iter()
                .filter(|(_, entry)| !entry.resolved && !resolved.contains(entry.call_id.as_str()))
                .map(|(key, _)| key.clone())
                .collect()
        })
    }

    async fn mark_resolved(&self, key: &str) -> Result<(), LedgerError> {
        let state = self.record.state.update(|state| {
            state.version += 1;
            if let Some(held) = state.holds.get_mut(key) {
                held.resolved = true;
            }
            state.clone()
        });
        self.record.persist(&state).await.map_err(journal_err)
    }
}

impl HoldLedger for GateHolds {
    fn hold<'a>(
        &'a self,
        key: &'a str,
        call: HoldCall<'a>,
        card: &'a RawValue,
    ) -> HostFuture<'a, Result<(), LedgerError>> {
        Box::pin(async move {
            self.record.verify_fence().await.map_err(journal_err)?;
            if self
                .record
                .state
                .read(|state| state.holds.contains_key(key))
            {
                return Err(LedgerError::Hold(HoldError::Answered {
                    key: key.to_owned(),
                    answered: Answered::Approved,
                }));
            }
            let entry = HeldEntry {
                call_id: call.call_id.to_owned(),
                tool: call.tool.to_owned(),
                input: RawValue::from_string(call.input.get().to_owned()).map_err(journal_err)?,
                card: card.to_owned(),
                turn: call.turn_id.map(str::to_owned),
                resolved: false,
            };
            let state = self.record.state.update(|state| {
                state.version += 1;
                state.holds.insert(key.to_owned(), entry.clone());
                state.clone()
            });
            self.record.persist(&state).await.map_err(journal_err)
        })
    }

    fn resolve<'a>(
        &'a self,
        key: &'a str,
        answer: Answer,
    ) -> HostFuture<'a, Result<Resumption, LedgerError>> {
        Box::pin(async move {
            self.record.verify_fence().await.map_err(journal_err)?;
            let Some(entry) = self
                .record
                .state
                .read(|state| state.holds.get(key).cloned())
            else {
                return Err(LedgerError::Hold(HoldError::Unknown {
                    key: key.to_owned(),
                }));
            };
            if entry.resolved {
                return Ok(Resumption::Answered {
                    answer,
                    call_id: entry.call_id,
                    tool: entry.tool,
                });
            }
            let input = match &answer {
                Answer::Edited { input } => input.clone(),
                _ => entry.input.clone(),
            };
            self.mark_resolved(key).await?;
            self.resolved.update(|resolved| {
                resolved.insert(key.to_owned());
            });
            Ok(Resumption::Run {
                call_id: entry.call_id,
                input,
                tool: entry.tool,
            })
        })
    }

    fn running<'a>(&'a self, call_id: &'a str) -> HostFuture<'a, Option<Running>> {
        let resolved = self.resolved.get();
        Box::pin(async move {
            self.record.state.read(|state| {
                state
                    .holds
                    .iter()
                    .find(|(_, entry)| entry.call_id == call_id && !entry.resolved)
                    .and_then(|(key, entry)| {
                        resolved.contains(key).then(|| Running {
                            input: entry.input.clone(),
                            key: key.clone(),
                        })
                    })
            })
        })
    }

    fn claim<'a>(&'a self, key: &'a str) -> HostFuture<'a, bool> {
        Box::pin(async move { self.resolved.update(|resolved| resolved.remove(key)) })
    }

    fn release<'a>(&'a self, key: &'a str) -> HostFuture<'a, Result<(), LedgerError>> {
        Box::pin(async move {
            self.record.verify_fence().await.map_err(journal_err)?;
            if self
                .record
                .state
                .read(|state| state.holds.get(key).is_some_and(|entry| !entry.resolved))
            {
                self.mark_resolved(key).await?;
            }
            Ok(())
        })
    }
}

impl RemoteBarrier for GateHolds {
    fn settle(&self) -> HostFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.record
                .verify_fence()
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn carry(&self, _carried: Carried) -> HostFuture<'_, Result<bool, String>> {
        Box::pin(async move { Ok(false) })
    }
}
