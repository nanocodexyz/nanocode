use std::sync::Arc;

use nanocode_gatelog::Session;
use nanocode_gates::{GateFactLog, GatesError, SharedGates};
use nanocode_sync::Atom;
use nanocode_tool_host::turn_types::Unfit;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, value::RawValue};

use crate::{
    durability::StoreError,
    input::Prompt,
    session_log::{LogPage, LoggedEvent, TurnRecord, TurnState},
    turn_inbox::Envelope,
    turn_log::Recording,
};

fn encoding(error: serde_json::Error) -> StoreError {
    StoreError::NotCommitted(format!("encode log record: {error}"))
}

pub(crate) fn raw(value: &impl Serialize) -> Result<Box<RawValue>, StoreError> {
    serde_json::value::to_raw_value(value).map_err(encoding)
}

pub(crate) fn logged(
    seq: u64,
    request_id: Option<&str>,
    at: u64,
    event: Box<RawValue>,
) -> LoggedEvent {
    LoggedEvent {
        seq,
        request_id: request_id.map(str::to_owned),
        created_at: at,
        event,
    }
}

pub(crate) fn page_of(events: Vec<LoggedEvent>, start: u64, has_more: bool) -> LogPage {
    LogPage {
        next_cursor: events.last().map_or(start, |event| event.seq),
        has_more,
        events,
    }
}

pub(crate) fn queued_record(
    request_id: String,
    digest: String,
    prompt: Option<Prompt>,
    hand: Option<String>,
    metadata: Box<RawValue>,
    first_seq: u64,
) -> TurnRecord {
    TurnRecord {
        request_id,
        state: TurnState::Queued,
        digest,
        prompt,
        hand,
        metadata,
        cancel_requested: false,
        note: None,
        first_seq,
        last_seq: None,
        result: None,
        retry: None,
    }
}

pub(crate) fn mark_started(record: &mut TurnRecord) {
    if !record.state.is_terminal() {
        record.state = TurnState::Running;
        record.note = None;
        record.retry = None;
    }
}

pub(crate) fn steered_fields() -> Map<String, Value> {
    Map::from_iter([
        ("cancelled".to_owned(), Value::Bool(true)),
        ("steered".to_owned(), Value::Bool(true)),
    ])
}

#[derive(Serialize)]
pub(crate) struct Lifecycle<'a> {
    #[serde(rename = "type")]
    pub(crate) kind: &'static str,
    pub(crate) request_id: &'a str,
}

#[derive(Serialize)]
pub(crate) struct Outcome<'a> {
    #[serde(rename = "type")]
    pub(crate) kind: &'static str,
    pub(crate) request_id: &'a str,
    pub(crate) status: &'static str,
    #[serde(flatten)]
    pub(crate) fields: &'a Map<String, Value>,
}

#[derive(Serialize)]
pub(crate) struct Replacement<'a> {
    #[serde(rename = "type")]
    pub(crate) kind: &'static str,
    pub(crate) request_id: &'a str,
    pub(crate) edit_id: &'a str,
    pub(crate) digest: &'a str,
}

pub(crate) fn encoded_live(
    recording: &Recording<'_>,
) -> Result<Vec<(Box<RawValue>, Option<String>)>, String> {
    recording
        .events
        .iter()
        .zip(recording.request_ids)
        .map(|(event, request_id)| {
            let live = serde_json::value::to_raw_value(&Envelope {
                event,
                annotation: recording.annotation,
            })
            .map_err(|error| format!("encode agent event: {error}"))?;
            Ok((live, request_id.clone()))
        })
        .collect()
}

pub(crate) fn gate_store_error(error: GatesError) -> StoreError {
    match error {
        GatesError::Store(error) => error,
        error => StoreError::NotCommitted(error.to_string()),
    }
}

pub(crate) struct GateRecord<S> {
    facts: Arc<GateFactLog>,
    store: SharedGates,
    session: Session,
    pub(crate) state: Atom<S>,
}

impl<S: Default + Serialize + DeserializeOwned> GateRecord<S> {
    pub(crate) async fn open(
        facts: Arc<GateFactLog>,
        store: SharedGates,
        prefix: &str,
        session_id: &str,
        label: &str,
    ) -> Result<Self, StoreError> {
        let session = Session::new(format!("{prefix}{session_id}"));
        let state = if store.keeps_records() {
            match store
                .records()
                .await?
                .into_iter()
                .find(|(id, _)| id == session.id())
            {
                Some((_, body)) => serde_json::from_slice::<S>(&body).map_err(|error| {
                    StoreError::Backend(format!(
                        "corrupt gate {label} record for {}: {error}",
                        session.id()
                    ))
                })?,
                None => S::default(),
            }
        } else {
            S::default()
        };
        Ok(Self {
            facts,
            store,
            session,
            state: Atom::new(state),
        })
    }

    pub(crate) fn session_id(&self) -> &str {
        self.session.id()
    }

    pub(crate) async fn verify_fence(&self) -> Result<(), StoreError> {
        self.facts.verify_fence().await.map_err(gate_store_error)
    }

    pub(crate) async fn persist(&self, state: &S) -> Result<(), StoreError> {
        if !self.store.keeps_records() {
            return Ok(());
        }
        let epoch = self.facts.head_epoch().await.map_err(gate_store_error)?;
        let body = serde_json::to_vec(state)
            .map_err(|error| StoreError::NotCommitted(error.to_string()))?;
        self.store
            .put_record_fenced(&self.session, epoch, &body)
            .await
    }

    pub(crate) fn last_persist_bytes(&self) -> usize {
        self.state.read(|state| {
            serde_json::to_vec(state)
                .map(|bytes| bytes.len())
                .unwrap_or(0)
        })
    }
}

#[derive(Debug)]
pub enum WakeError {
    Full { max: usize },
    Store(StoreError),
    Unfit(Unfit),
}

impl std::fmt::Display for WakeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Full { max } => write!(
                formatter,
                "this session already holds its {max} wakes: disarm one or raise the policy's wakes_max"
            ),
            Self::Store(error) => error.fmt(formatter),
            Self::Unfit(unfit) => unfit.fmt(formatter),
        }
    }
}

impl std::error::Error for WakeError {}

impl From<StoreError> for WakeError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Heard {
    pub full: Vec<(String, u64)>,
    pub heard: Vec<(String, u64)>,
}

#[derive(Clone, Debug)]
pub enum Fire {
    Fired {
        event: LoggedEvent,
        next: Option<u64>,
        record: TurnRecord,
    },
    NotDue,
    Stale,
    Taken(TurnRecord),
}
