mod blob;
mod fact;
mod payload;
pub mod sim;
mod sql;
mod staged;
mod state;
mod store;
mod text;

use std::fmt;

pub use blob::{BlobKey, BlobStore, BlobUrl, SharedBlobStore, base64_data_url, get_blob};
pub use fact::{
    AgentMessageInput, Append, Base, BlobRef, BlockRef, COMPLETION_REQUEST_PREFIX, ContentRef,
    DIGEST_BYTES, Decision, Digest, Divergence, DurableFold, EffectResult, Fact, FactHistory,
    FactLog, FactLogs, FactSink, FactToolOutcome, FactTranscriptItem, FactTurn, FactTurnStatus,
    FoldError, Folded, Input, InputKind, Intent, IntentTarget, MARKER_FORMATS, MOVED, Marker,
    MarkerFormat, ModelOut, Opening, Outcome, OwnedFact, PENDING_AFTER, PackRead, PackSource,
    Packed, Replay, SectionSource, Seen, Snapshot, Split, Start, StoredFact, TurnStatus,
    VALUE_INLINE_BYTES, Value, Values, commit_fact, commit_fact_with, fold_facts, moved_after,
    pending_after, referenced,
};
pub use payload::EncodedPayload;
pub use sql::{
    Collected, ConcurrentIndex, Migrated, Migration, MissingColumn, Purged, Schema, Sql, SqlAccess,
    SqlDialect, SqlParam, SqlQuery, SqlRow, SqlSink, SqlStatement, SqlStore, Unreachable,
    build_index_concurrently, drop_index_concurrently, migrate_format, migrate_format_after_miss,
    migrate_format_then,
};
pub use staged::{StagedStore, StagedWrites};
pub use state::{
    CoveredPage, DurableCheckpoint, FirstReceipt, IdentifiedSteerReceipt, JournalState,
    OperationState, OperationStatus, Operations, RetainedCheckpoint, SteerScan, SteerState,
    StepState, StepStatus, Transition,
};
pub use store::{
    BriefFilter, BriefState, ChildPlace, ChildScopes, Colocation, Committed, EventCursor, EventHit,
    EventHits, EventOrder, EventPage, EventQuery, EventRange, IndexedState, KnownSummary, Lease,
    ListedState, ListedSummary, Loading, MemoryBudgeted, OwnedCommit, OwnedState, OwnerId,
    OwnerToken, Settle, StateCommit, StateCursor, StatePage, StateQuery, StateReader, StateStore,
    StateSummary, Statements, StoreError, StoreEvent, StoreFuture, StoreHandles, StoreRecord,
    StoreReplacement, StoreUpdate, StoredEvent, StoredState, SummaryFilter, SummaryUpdate,
    WakeRider, WakeSummary, preview_text, prompt_preview, prompt_text,
};
pub use text::Text;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    SteerConflict {
        message_id: String,
    },
    SteerWithdrawn {
        message_id: String,
    },
    SteerUnknown {
        message_id: String,
    },
    SteerRangeExhausted {
        operation_id: String,
    },
    Store(StoreError),
    Decode {
        revision: u64,
        source: serde_json::Error,
    },
    InvalidState(String),
    StepChanged {
        operation_id: String,
        step_id: String,
    },
    OperationConflict {
        operation_id: String,
    },
    OperationBlocked {
        operation_id: String,
        pending_id: String,
    },
    StepNotStarted {
        operation_id: String,
        step_id: String,
    },
    OperationTerminal {
        operation_id: String,
    },
    OperationActive {
        operation_id: String,
    },
    ModelOwnerActive,
    ModelOwnerFenced,
    OperationNotClaimed {
        operation_id: String,
    },
    AttemptNotStarted {
        operation_id: String,
    },
    AttemptActive {
        operation_id: String,
    },
    CancellationCheckpointRequired {
        operation_id: String,
    },
    RuntimeUnavailable,
    DriverStopped,
    UnsupportedFamily(String),
    SessionNotFound {
        session_id: String,
    },
    SessionExists {
        session_id: String,
    },
    InvalidPayload(serde_json::Error),
    MissingPayload {
        part: PayloadPart,
        key: String,
        of: Option<String>,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SteerConflict { message_id: m } => {
                write!(f, "steering message `{m}` already has different input")
            }
            Self::SteerWithdrawn { message_id: m } => {
                write!(f, "steering message `{m}` was withdrawn")
            }
            Self::SteerUnknown { message_id: m } => write!(
                f,
                "steering message `{m}` cannot be carried: the session pruned receipts that may hold it"
            ),
            Self::SteerRangeExhausted { operation_id: op } => write!(
                f,
                "carried steers would exceed operation `{op}`'s steer counter range"
            ),
            Self::Store(v) => fmt::Display::fmt(v, f),
            Self::Decode { revision, source } => {
                write!(
                    f,
                    "durability state at revision {revision} is invalid: {source}"
                )
            }
            Self::InvalidState(v) => write!(f, "invalid durability state: {v}"),
            Self::StepChanged {
                operation_id: op,
                step_id: s,
            } => write!(
                f,
                "invalid durability state: step `{s}` in operation `{op}` changed definition"
            ),
            Self::OperationConflict { operation_id: op } => {
                write!(f, "durable operation `{op}` already has different input")
            }
            Self::OperationBlocked {
                operation_id: op,
                pending_id: p,
            } => write!(
                f,
                "durable operation `{op}` is blocked by unfinished operation `{p}`"
            ),
            Self::StepNotStarted {
                operation_id: op,
                step_id: s,
            } => {
                write!(f, "durable step `{s}` in operation `{op}` was not started")
            }
            Self::OperationTerminal { operation_id: op } => {
                write!(f, "durable operation `{op}` is already terminal")
            }
            Self::OperationActive { operation_id: op } => {
                write!(f, "durable operation `{op}` is already active")
            }
            Self::ModelOwnerActive => {
                f.write_str("durability state has a live authoritative model owner")
            }
            Self::ModelOwnerFenced => {
                f.write_str("durability model owner was fenced by a newer owner")
            }
            Self::OperationNotClaimed { operation_id: op } => {
                write!(f, "durable operation `{op}` is not claimed by this owner")
            }
            Self::AttemptNotStarted { operation_id: op } => {
                write!(f, "durable operation `{op}` has not begun an attempt")
            }
            Self::AttemptActive { operation_id: op } => {
                write!(f, "durable operation `{op}` already has an active attempt")
            }
            Self::CancellationCheckpointRequired { operation_id: op } => write!(
                f,
                "active durable operation `{op}` cancellation requires a checkpoint"
            ),
            Self::RuntimeUnavailable => f.write_str("durability requires an active Tokio runtime"),
            Self::DriverStopped => f.write_str("durability driver stopped"),
            Self::UnsupportedFamily(v) => {
                write!(
                    f,
                    "no checkpoint format is registered for harness family `{v}`"
                )
            }
            Self::SessionNotFound { session_id: s } => write!(f, "unknown session `{s}`"),
            Self::SessionExists { session_id: s } => {
                write!(f, "session `{s}` already exists; open it instead")
            }
            Self::InvalidPayload(v) => write!(f, "durability payload is invalid JSON: {v}"),
            Self::MissingPayload { part, key, of } => {
                write!(f, "invalid durability state: missing payload {part} {key}")?;
                match of {
                    Some(of) => write!(f, " of {of}"),
                    None => Ok(()),
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PayloadPart {
    Record,
    Chunk,
    Manifest,
}

impl fmt::Display for PayloadPart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Record => "record",
            Self::Chunk => "chunk",
            Self::Manifest => "manifest",
        })
    }
}

impl Error {
    #[must_use]
    pub fn missing_payload(part: PayloadPart, key: impl Into<String>, of: Option<String>) -> Self {
        let missing = Self::MissingPayload {
            part,
            key: key.into(),
            of,
        };
        if sim::mutated(sim::Mutation::PayloadMissingUntyped) {
            return Self::InvalidState(
                missing
                    .to_string()
                    .trim_start_matches("invalid durability state: ")
                    .to_owned(),
            );
        }
        missing
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(v) => std::error::Error::source(v),
            Self::Decode { source, .. } => Some(source),
            Self::InvalidPayload(v) => Some(v),
            _ => None,
        }
    }
}

impl From<StoreError> for Error {
    fn from(source: StoreError) -> Self {
        Self::Store(source)
    }
}

impl From<serde_json::Error> for Error {
    fn from(source: serde_json::Error) -> Self {
        Self::InvalidPayload(source)
    }
}
