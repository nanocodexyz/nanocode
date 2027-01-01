use std::collections::BTreeMap;
use std::sync::Arc;

use nanocode_gates::{GateFactLog, SharedGates};
use nanocode_sync::Atom;
use nanocode_tool_host::turn_types::{ArmedWake, Wake};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, value::RawValue};

use crate::{
    durability::{StoreError, WakeRider, WakeSummary},
    gate_log::GateLog,
    log_common::{Fire, GateRecord, Heard, WakeError},
    session_log::{Submission, Submitted},
    turn_log::TurnLog,
};

const WAKE_RECORD_PREFIX: &str = "nanocode-wakes:";

#[derive(Clone, Serialize, Deserialize)]
struct StoredWake {
    generation: u64,
    wake: Wake,
    heard: Vec<Box<RawValue>>,
}

impl StoredWake {
    fn armed(&self) -> ArmedWake {
        ArmedWake {
            generation: self.generation,
            wake: self.wake.clone(),
            heard: self.heard.clone(),
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct WakeState {
    wakes: BTreeMap<String, StoredWake>,
    next_generation: u64,
    #[serde(default)]
    version: u64,
}

impl WakeState {
    fn summary(&self) -> WakeSummary {
        let mut topics = Vec::new();
        let mut next_due: Option<u64> = None;
        for stored in self.wakes.values() {
            let armed = stored.armed();
            if !armed.full()
                && let Some(on) = &armed.wake.on
            {
                topics.push(on.topic.clone());
            }
            if let Some(due) = armed.due_at() {
                next_due = Some(next_due.map_or(due, |min| min.min(due)));
            }
        }
        topics.sort();
        topics.dedup();
        WakeSummary { next_due, topics }
    }
}

pub struct GateWakes {
    record: GateRecord<WakeState>,
    index: Atom<Option<Arc<dyn WakeRider>>>,
    wakes_max: Option<usize>,
}

impl GateWakes {
    pub async fn open(
        facts: Arc<GateFactLog>,
        store: SharedGates,
        session_id: &str,
        wakes_max: Option<usize>,
    ) -> Result<Self, StoreError> {
        Ok(Self {
            record: GateRecord::open(facts, store, WAKE_RECORD_PREFIX, session_id, "wake").await?,
            index: Atom::new(None),
            wakes_max,
        })
    }

    pub fn last_persist_bytes(&self) -> usize {
        self.record.last_persist_bytes()
    }

    async fn save(&self, state: &WakeState) -> Result<(), StoreError> {
        self.record.persist(state).await?;
        if let Some(index) = self.index.read(Clone::clone) {
            let summary = state.summary();
            if let Err(error) = index.write(self.record.session_id(), &summary).await {
                nanocode_trace::warn!(
                    %error,
                    "a gate wake index write failed; it stays stale until index_wakes"
                );
            }
        }
        Ok(())
    }

    pub async fn index_wakes(&self, index: Arc<dyn WakeRider>) -> Result<(), StoreError> {
        index.prepare().await?;
        let summary = self.record.state.read(WakeState::summary);
        index.write(self.record.session_id(), &summary).await?;
        self.index.set(Some(index));
        Ok(())
    }

    pub async fn arm(&self, key: &str, wake: Wake) -> Result<u64, WakeError> {
        wake.fit().map_err(WakeError::Unfit)?;
        self.record.verify_fence().await?;
        let (generation, state) = self.record.state.update(|state| {
            if let Some(max) = self.wakes_max
                && !state.wakes.contains_key(key)
                && state.wakes.len() >= max
            {
                return Err(WakeError::Full { max });
            }
            state.next_generation += 1;
            state.version += 1;
            let generation = state.next_generation;
            state.wakes.insert(
                key.to_owned(),
                StoredWake {
                    generation,
                    wake: wake.clone(),
                    heard: Vec::new(),
                },
            );
            Ok((generation, state.clone()))
        })?;
        self.save(&state).await?;
        Ok(generation)
    }

    pub async fn disarm(&self, key: &str) -> Result<Option<u64>, StoreError> {
        self.record.verify_fence().await?;
        let (generation, state) = self.record.state.update(|state| {
            let generation = state.wakes.remove(key).map(|wake| wake.generation);
            if generation.is_some() {
                state.version += 1;
            }
            (generation, generation.map(|_| state.clone()))
        });
        if let Some(state) = state {
            self.save(&state).await?;
        }
        Ok(generation)
    }

    pub async fn hear(
        &self,
        topic: &str,
        fields: &Map<String, Value>,
        event: Box<RawValue>,
    ) -> Result<Heard, StoreError> {
        self.record.verify_fence().await?;
        let (heard, state) = self.record.state.update(|state| {
            let mut heard = Heard::default();
            for (key, stored) in &mut state.wakes {
                let armed = stored.armed();
                if !armed.hears(topic, fields) {
                    continue;
                }
                assert!(armed.wake.on.is_some(), "a wake that hears has a trigger");
                let found = (key.clone(), stored.generation);
                if armed.full() {
                    heard.full.push(found);
                } else {
                    stored.heard.push(event.clone());
                    heard.heard.push(found);
                }
            }
            let updated = if heard.heard.is_empty() {
                None
            } else {
                state.version += 1;
                Some(state.clone())
            };
            (heard, updated)
        });
        if let Some(state) = state {
            self.save(&state).await?;
        }
        Ok(heard)
    }

    pub fn wake(&self, key: &str) -> Option<ArmedWake> {
        self.record
            .state
            .read(|state| state.wakes.get(key).map(StoredWake::armed))
    }

    pub fn due_wakes(&self, now_ms: u64) -> Vec<(String, ArmedWake)> {
        self.record.state.read(|state| {
            state
                .wakes
                .iter()
                .map(|(key, stored)| (key.clone(), stored.armed()))
                .filter(|(_, armed)| armed.due(now_ms))
                .collect()
        })
    }

    pub fn next_due(&self) -> Option<u64> {
        self.record.state.read(|state| state.summary().next_due)
    }

    pub async fn fire(
        &self,
        key: &str,
        generation: u64,
        now_ms: u64,
        gate_log: &GateLog,
        submission: &Submission,
        next: Option<Wake>,
    ) -> Result<Fire, WakeError> {
        if let Some(next) = &next {
            next.fit().map_err(WakeError::Unfit)?;
        }
        let Some(armed) = self
            .wake(key)
            .filter(|armed| armed.generation == generation)
        else {
            return Ok(Fire::Stale);
        };
        if !armed.due(now_ms) {
            return Ok(Fire::NotDue);
        }
        match gate_log.submit(submission).await? {
            Submitted::TooLarge { .. } => Err(WakeError::Store(StoreError::NotCommitted(
                "the fired wake's submission is too large".to_owned(),
            ))),
            Submitted::Existing(record) | Submitted::Conflict(record) => {
                self.complete_fire(key, next).await?;
                Ok(Fire::Taken(record))
            }
            Submitted::Accepted { .. } => {
                let next_gen = self.complete_fire(key, next).await?;
                match gate_log.start(&submission.request_id).await? {
                    Some(started) => Ok(Fire::Fired {
                        event: started.event,
                        next: next_gen,
                        record: started.record,
                    }),
                    None => Ok(Fire::Stale),
                }
            }
        }
    }

    async fn complete_fire(&self, key: &str, next: Option<Wake>) -> Result<Option<u64>, WakeError> {
        let (next_gen, state) = self.record.state.update(|state| {
            state.wakes.remove(key);
            state.version += 1;
            let next_gen = next.as_ref().map(|wake| {
                state.next_generation += 1;
                let generation = state.next_generation;
                state.wakes.insert(
                    key.to_owned(),
                    StoredWake {
                        generation,
                        wake: wake.clone(),
                        heard: Vec::new(),
                    },
                );
                generation
            });
            (next_gen, state.clone())
        });
        self.save(&state).await?;
        Ok(next_gen)
    }
}
